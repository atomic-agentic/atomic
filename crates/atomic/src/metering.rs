// SPDX-License-Identifier: Apache-2.0

//! Metering atoms' model calls, and exec atoms' commands, against the
//! durable usage ledger.
//!
//! A [`RunBudget`] holds a workflow run's resolved caps and the ledger. For
//! each atom step it makes a [`Metering`] that admits every model call
//! against the atom's own allowance and the run's, under a request id made
//! from the run, the step's stable position and the call's index, so a
//! re-run of the step after a crash makes new attempts at the same requests
//! instead of new requests. Each admission reserves the call's whole bound
//! from the price table and call bound in [`BudgetSettings`], and the call
//! is held to it: it is sent with the bound's output tokens as its output
//! limit and cut off when the bound's time runs out. Each settlement records
//! what the provider reported, priced the same way.
//!
//! An exec atom's command is admitted the same way, as work under the model
//! name [`atomic_core::usage::WORK_MODEL`]: no tokens and no cost, so only
//! its time is checked, and all the active time its allowances have left,
//! at most its own limit, as a turn takes. It is cut off when that runs out.
//! Its charge runs from its admission to its settlement, so it also takes in
//! starting its runner, trying again while another runner held its
//! workspace, and storing its output files: those are charged but not cut
//! off. A command the cap bounds can so take its run past the cap by up to
//! its runner's grace ([`atomic_exec::runner::RUNNER_GRACE`], 30 s), two
//! retries a second apart, and about 1.4 s of backoff while a sweep holds
//! the artifact store: about 35 s, plus the time its output files take to
//! store. Each exec step running at once can go past by that much.
//!
//! A run's caps, prices and call bounds are resolved once, before it starts,
//! into a [`BudgetPlan`] the run keeps: a resumed run is metered as it began,
//! whatever the settings say by then. The caps the person who runs atomic set
//! are ceilings there ([`atomic_core::budget::Ceilings`]): no cap a plan
//! records sits above them, and the plan keeps them beside its caps.

use atomic_core::budget::{
    Budget, BudgetError, BudgetSettings, CallBound, Ceilings, LEAST_WORK, Level, Price, Resolved,
    check_work_room, resolve,
};
#[cfg(all(unix, feature = "cold-retry-spike"))]
use atomic_core::usage::TurnDispatchGrant;
use atomic_core::usage::{
    Call, Exhausted, Limit, Meter, MeterError, MeterFuture, Metering, Outcome, Release, Ticket,
    Usage,
};
use atomic_durable::usage::{
    Admission, Caps, Charge, GuardedAdmission, Ledger, Request, Scope, Settlement, heartbeat_every,
};
use atomic_durable::{Durare, StepInfo};
use atomic_graph::renderer_admission::{TurnAuthority, TurnDecline};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// A run's budgets, resolved once: the run's caps, each model atom's caps
/// and model by name, and the call bound and prices of the models the run
/// calls. A run keeps the plan it started with, and each atom runs on the
/// model the plan names for it. Stored with the run, so it reads past fields
/// a later version adds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BudgetPlan {
    /// The run's caps, children included.
    pub run: Resolved,
    /// Each model atom's caps, by atom name.
    pub atoms: BTreeMap<String, Resolved>,
    /// The model each model atom calls, by atom name.
    pub models: BTreeMap<String, String>,
    /// Additional models a graph atom may call when its host item route is
    /// selected. The endpoint catalog and every model's price are admitted
    /// before the first lane, while a lane's exact choice is checkpointed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub routed_models: BTreeMap<String, Vec<String>>,
    /// Each exec atom's caps, by atom name: its command's active time is
    /// charged to them and to the run's. A plan without them reads, as one
    /// with none, but a run that needs them refuses it.
    #[serde(default)]
    pub exec: BTreeMap<String, Resolved>,
    /// The most one call may use, when its model has no maximum of its own.
    pub call: PlannedCall,
    /// The price table, cut to the models the run calls.
    #[serde(default)]
    pub pricing: BTreeMap<String, PlannedPrice>,
    /// The person's own caps the run's were resolved against, kept so the run
    /// is held to them however its settings change, and so a plan recorded
    /// elsewhere is checked against them (`validate`). Every cap in a plan
    /// already holds to them; a plan recorded before they were kept has none,
    /// which caps nothing.
    #[serde(default)]
    pub ceilings: Ceilings,
    /// Whether the plan was held to the ceilings and prices of the person
    /// it ran for when it was made or pinned. A plan without the record reads
    /// as `false` and is treated as not held: a run resumed or recovered with
    /// one is held to the person's ceilings and prices then. Runs of an
    /// earlier layout are not continued at all, so this is a fail-closed guard
    /// for a plan of this layout that lacks the record. A plan held already
    /// keeps its own, whatever the configuration says by then.
    #[serde(default)]
    pub held: bool,
}

/// [`atomic_core::budget::CallBound`], as a plan keeps it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlannedCall {
    /// Input tokens.
    pub input_tokens: u64,
    /// Output tokens, including reasoning.
    pub output_tokens: u64,
    /// Active minutes.
    pub minutes: f64,
}

/// [`Price`], as a plan keeps it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlannedPrice {
    /// US dollars per million input tokens.
    pub input_usd_per_mtok: f64,
    /// US dollars per million output tokens.
    pub output_usd_per_mtok: f64,
    /// The most input tokens one call takes, if not the call bound's.
    #[serde(default)]
    pub max_input_tokens: Option<u64>,
    /// The most output tokens one call returns, if not the call bound's.
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
}

impl BudgetPlan {
    /// Resolve the plan of a run with its own limits `declared` whose model
    /// atoms are `atoms`, each by name with its limits and model, against
    /// `settings`. Fails on a budget that cannot be resolved, such as a
    /// dollar cap on an unpriced model or a cap with no room for one call.
    pub fn resolve(
        settings: &BudgetSettings,
        declared: &Budget,
        atoms: &[(&str, &Budget, &str)],
        exec: &[(&str, &Budget)],
    ) -> Result<Self, (Option<String>, BudgetError)> {
        let models: Vec<&str> = atoms.iter().map(|(_, _, model)| *model).collect();
        let run = resolve(declared, Level::Workflow, settings, &models).map_err(|e| (None, e))?;
        let mut resolved = BTreeMap::new();
        for (name, budget, model) in atoms {
            let caps = resolve(budget, Level::Atom, settings, &[model])
                .map_err(|e| (Some((*name).to_owned()), e))?;
            resolved.insert((*name).to_owned(), caps);
        }
        // An exec atom calls no model: its caps need no price, and its
        // tokens and cost stay at nothing. Its minutes, and the run's, must
        // leave room to start its command.
        let mut exec_caps = BTreeMap::new();
        for (name, budget) in exec {
            let caps = resolve(budget, Level::Atom, settings, &[])
                .and_then(|caps| check_work_room(&caps, Level::Atom).map(|()| caps))
                .map_err(|e| (Some((*name).to_owned()), e))?;
            exec_caps.insert((*name).to_owned(), caps);
        }
        if !exec.is_empty() {
            check_work_room(&run, Level::Workflow).map_err(|e| (None, e))?;
        }
        Ok(Self {
            run,
            atoms: resolved,
            exec: exec_caps,
            models: atoms
                .iter()
                .map(|(name, _, model)| ((*name).to_owned(), (*model).to_owned()))
                .collect(),
            routed_models: BTreeMap::new(),
            call: PlannedCall {
                input_tokens: settings.call.input_tokens,
                output_tokens: settings.call.output_tokens,
                minutes: settings.call.minutes,
            },
            pricing: settings
                .pricing
                .iter()
                .filter(|(model, _)| models.contains(&model.as_str()))
                .map(|(model, p)| {
                    (
                        model.clone(),
                        PlannedPrice {
                            input_usd_per_mtok: p.input_usd_per_mtok,
                            output_usd_per_mtok: p.output_usd_per_mtok,
                            max_input_tokens: p.max_input_tokens,
                            max_output_tokens: p.max_output_tokens,
                        },
                    )
                })
                .collect(),
            ceilings: settings.ceilings.clone(),
            held: true,
        })
    }

    /// Admit every model in an operator's graph endpoint catalog before the
    /// run begins. All models share the same atom and workflow caps; resolving
    /// each cap against the whole catalog checks the largest call reservation
    /// and refuses an unpriced option under a dollar cap.
    pub fn resolve_routed(
        settings: &BudgetSettings,
        declared: &Budget,
        atoms: &[(&str, &Budget)],
        exec: &[(&str, &Budget)],
        models: &[&str],
    ) -> Result<Self, (Option<String>, BudgetError)> {
        let Some(primary) = models.first() else {
            return Err((
                None,
                BudgetError::Default {
                    setting: "model.lanes.endpoints".into(),
                    message: "must name at least one model".into(),
                },
            ));
        };
        let single = atoms
            .iter()
            .map(|(name, budget)| (*name, *budget, *primary))
            .collect::<Vec<_>>();
        let mut plan = Self::resolve(settings, declared, &single, exec)?;
        plan.run = resolve(declared, Level::Workflow, settings, models).map_err(|e| (None, e))?;
        for (name, budget) in atoms {
            let caps = resolve(budget, Level::Atom, settings, models)
                .map_err(|e| (Some((*name).to_owned()), e))?;
            plan.atoms.insert((*name).to_owned(), caps);
            plan.routed_models.insert(
                (*name).to_owned(),
                models.iter().map(|model| (*model).to_owned()).collect(),
            );
        }
        plan.pricing = settings
            .pricing
            .iter()
            .filter(|(model, _)| models.contains(&model.as_str()))
            .map(|(model, price)| {
                (
                    model.clone(),
                    PlannedPrice {
                        input_usd_per_mtok: price.input_usd_per_mtok,
                        output_usd_per_mtok: price.output_usd_per_mtok,
                        max_input_tokens: price.max_input_tokens,
                        max_output_tokens: price.max_output_tokens,
                    },
                )
            })
            .collect();
        Ok(plan)
    }

    /// The call bound and prices the plan meters under, held to the caps its
    /// run was resolved under.
    pub fn settings(&self) -> BudgetSettings {
        BudgetSettings {
            call: CallBound {
                input_tokens: self.call.input_tokens,
                output_tokens: self.call.output_tokens,
                minutes: self.call.minutes,
            },
            ceilings: self.ceilings.clone(),
            pricing: self
                .pricing
                .iter()
                .map(|(model, p)| {
                    (
                        model.clone(),
                        Price {
                            input_usd_per_mtok: p.input_usd_per_mtok,
                            output_usd_per_mtok: p.output_usd_per_mtok,
                            max_input_tokens: p.max_input_tokens,
                            max_output_tokens: p.max_output_tokens,
                        },
                    )
                })
                .collect(),
            ..BudgetSettings::default()
        }
    }

    /// Check that nothing in the plan sits above `ceilings`, which `whose`
    /// names: the run's caps above the workflow ceilings and each atom's,
    /// exec atoms' included, above the atom ceilings, in tokens, minutes and
    /// dollars, where a cap of no dollars at all is above any dollar
    /// ceiling; and the plan's call bound, and each model's per-call maxima
    /// in its prices, above the call ceilings.
    pub fn held_to(&self, ceilings: &Ceilings, whose: &str) -> Result<(), String> {
        let minutes = |ms: u64| format!("{}", ms as f64 / 60_000.0);
        let usd = |micro: u64| format!("{:.6}", micro as f64 / 1e6);
        let over = |what: &str, field: &str, cap: String, limit: String| {
            Err(format!(
                "{what}: its {field} cap ({cap}) is above the cap of {limit} {whose}"
            ))
        };
        let held = |what: &str, caps: &Resolved, capped: &Budget| {
            if let Some(tokens) = capped.tokens
                && caps.tokens > tokens
            {
                return over(
                    what,
                    "tokens",
                    caps.tokens.to_string(),
                    format!("{tokens} tokens"),
                );
            }
            if let Some(millis) = capped.millis
                && caps.millis > millis
            {
                return over(what, "minutes", minutes(caps.millis), minutes(millis));
            }
            if let Some(limit) = capped.micro_usd {
                match caps.micro_usd {
                    Some(cap) if cap > limit => {
                        return over(what, "cost_usd", usd(cap), usd(limit));
                    }
                    None => return over(what, "cost_usd", "none".into(), usd(limit)),
                    Some(_) => {}
                }
            }
            Ok(())
        };
        held("the run", &self.run, &ceilings.held_by(Level::Workflow))?;
        for (atom, caps) in self.atoms.iter().chain(self.exec.iter()) {
            held(
                &format!("atom {atom}"),
                caps,
                &ceilings.held_by(Level::Atom),
            )?;
        }
        let call = &ceilings.call;
        let bound = |what: &str, field: &str, have: u64, cap: Option<u64>| match cap {
            Some(cap) if have > cap => over(what, field, have.to_string(), format!("{cap} tokens")),
            _ => Ok(()),
        };
        bound(
            "the call bound",
            "input_tokens",
            self.call.input_tokens,
            call.input_tokens,
        )?;
        bound(
            "the call bound",
            "output_tokens",
            self.call.output_tokens,
            call.output_tokens,
        )?;
        if let Some(cap) = call.minutes
            && self.call.minutes > cap
        {
            return over(
                "the call bound",
                "minutes",
                self.call.minutes.to_string(),
                cap.to_string(),
            );
        }
        for (model, price) in &self.pricing {
            let what = format!("the price of {model}");
            if let Some(max) = price.max_input_tokens {
                bound(&what, "max_input_tokens", max, call.input_tokens)?;
            }
            if let Some(max) = price.max_output_tokens {
                bound(&what, "max_output_tokens", max, call.output_tokens)?;
            }
        }
        Ok(())
    }

    /// Check that no price in the plan is below the one `current` sets for
    /// the same model, input or output, so a plan made elsewhere cannot make
    /// calls look cheaper than they are here; and, under a dollar ceiling in
    /// `current`, that every model the plan prices or calls is one `current`
    /// prices, so none is counted at a price nobody here set.
    pub fn priced_no_lower(&self, current: &BudgetSettings) -> Result<(), String> {
        let ceilings = &current.ceilings;
        let dollars = ceilings.atom.cost_usd.is_some() || ceilings.workflow.cost_usd.is_some();
        for (model, price) in &self.pricing {
            let Some(here) = current.pricing.get(model) else {
                if dollars {
                    return Err(format!(
                        "the price of {model}: your price table has none for it, under your own \
                         dollar cap"
                    ));
                }
                continue;
            };
            for (field, plan, ours) in [
                (
                    "input_usd_per_mtok",
                    price.input_usd_per_mtok,
                    here.input_usd_per_mtok,
                ),
                (
                    "output_usd_per_mtok",
                    price.output_usd_per_mtok,
                    here.output_usd_per_mtok,
                ),
            ] {
                if plan < ours {
                    return Err(format!(
                        "the price of {model}: its {field} ({plan}) is below your price of {ours}"
                    ));
                }
            }
        }
        if dollars
            && let Some(model) = self
                .models
                .values()
                .chain(self.routed_models.values().flatten())
                .find(|model| !current.pricing.contains_key(*model))
        {
            return Err(format!(
                "the run calls {model}, which your price table does not price, under your own \
                 dollar cap"
            ));
        }
        Ok(())
    }

    /// Check that the plan has caps and a model for each of `atoms`, every
    /// atom a run calls a model from, and caps for each of `exec`, every exec
    /// atom it runs: none runs unmetered.
    pub fn covers(&self, atoms: &[&str], exec: &[&str]) -> Result<(), String> {
        for atom in atoms {
            if !self.atoms.contains_key(*atom) || !self.models.contains_key(*atom) {
                return Err(format!(
                    "atom {atom} calls a model, and the plan has no caps or model for it"
                ));
            }
        }
        for atom in exec {
            if !self.exec.contains_key(*atom) {
                return Err(format!(
                    "atom {atom} runs a command, and the plan has no caps for it"
                ));
            }
        }
        Ok(())
    }

    /// Check a plan that came from outside, such as one pinned in a run's
    /// input: its settings in range, every cap leaving room for one call to
    /// its models and for one exec atom's command to start, a dollar cap
    /// only over priced models, and nothing above the ceilings recorded with
    /// the plan ([`held_to`](Self::held_to)).
    pub fn validate(&self) -> Result<(), String> {
        let settings = self.settings();
        settings.validate().map_err(|e| e.to_string())?;
        // A plan recorded elsewhere, or changed since, is held to the
        // ceilings it says it was resolved under, as one resolved here would
        // be. A plan recorded before they were kept has none, and caps
        // nothing by this.
        self.held_to(&self.ceilings, "the ceilings it was resolved under")?;
        let priced = |model: &str, caps: &Resolved, whose: &str| {
            if caps.micro_usd.is_some() && !settings.pricing.contains_key(model) {
                let unpriced = BudgetError::Unpriced {
                    model: model.to_owned(),
                };
                return Err(format!("{whose}: {unpriced}"));
            }
            Ok(())
        };
        for (atom, model) in &self.models {
            let caps = self.atoms.get(atom).ok_or_else(|| {
                format!("atom {atom} calls {model:?} and the plan has no caps for it")
            })?;
            let options = self.routed_models.get(atom);
            if options.is_some_and(|options| options.is_empty() || !options.contains(model)) {
                return Err(format!(
                    "atom {atom}: its routed model list omits its primary model"
                ));
            }
            for option in options.map_or_else(|| vec![model], |options| options.iter().collect()) {
                settings
                    .check_room(caps, Level::Atom, option)
                    .map_err(|e| format!("atom {atom}: {e}"))?;
                settings
                    .check_room(&self.run, Level::Workflow, option)
                    .map_err(|e| format!("the run: {e}"))?;
                priced(option, caps, &format!("atom {atom}"))?;
                priced(option, &self.run, "the run")?;
            }
        }
        for (atom, caps) in &self.exec {
            check_work_room(caps, Level::Atom).map_err(|e| format!("atom {atom}: {e}"))?;
            check_work_room(&self.run, Level::Workflow).map_err(|e| format!("the run: {e}"))?;
        }
        Ok(())
    }
}

/// A run's caps, for metering its atoms.
#[derive(Clone, Debug)]
pub struct RunBudget {
    ledger: Ledger,
    settings: Arc<BudgetSettings>,
    run: Resolved,
    /// The allowances the run sits under, root first, as a child run sits
    /// under its parent's.
    parents: Vec<Scope>,
}

/// A count as the ledger holds it: at most its largest amount.
fn int(v: u64) -> i64 {
    i64::try_from(v).map_or(atomic_durable::usage::MOST, |n| {
        n.min(atomic_durable::usage::MOST)
    })
}

/// Caps as the ledger holds them.
fn caps(r: &Resolved) -> Caps {
    Caps {
        tokens: int(r.tokens),
        millis: int(r.millis),
        micro_usd: r.micro_usd.map(int),
    }
}

impl RunBudget {
    /// The caps of a run that may call `models`, its own limits from
    /// `declared` and the rest from `settings`. Fails, before anything runs,
    /// on a dollar cap the price table cannot back.
    pub fn new(
        ledger: Ledger,
        settings: Arc<BudgetSettings>,
        declared: &Budget,
        models: &[&str],
    ) -> Result<Self, BudgetError> {
        let run = resolve(declared, Level::Workflow, &settings, models)?;
        Ok(Self {
            ledger,
            settings,
            run,
            parents: Vec::new(),
        })
    }

    /// The run's resolved caps.
    pub fn caps(&self) -> &Resolved {
        &self.run
    }

    /// The caps of a run metered under `plan`, as it was resolved.
    pub fn pinned(ledger: Ledger, plan: &BudgetPlan) -> Self {
        Self {
            ledger,
            settings: Arc::new(plan.settings()),
            run: plan.run.clone(),
            parents: Vec::new(),
        }
    }

    /// The same caps, for a run that sits under `parent`: every call is also
    /// charged against it, before the run's own allowance, so children of
    /// one parent share its room and cannot both take its last reservation.
    pub fn under(mut self, parent: Scope) -> Self {
        self.parents.push(parent);
        self
    }

    /// Charge every call of this run to run `parent` as well, against its
    /// caps `parent_caps`: a run a model started spends no more than the
    /// run that started it has left.
    pub fn under_run(self, parent: &str, parent_caps: &Resolved) -> Self {
        self.under(Scope::run(parent, caps(parent_caps)))
    }

    /// Charge a durable child lane against its parent graph run's pinned cap.
    pub fn under_parent_run(self, parent: &str, plan: &BudgetPlan) -> Self {
        self.under(Scope::run(parent, caps(&plan.run)))
    }

    /// The caps of an atom calling `model` with its own limits `declared`.
    pub fn atom(&self, declared: &Budget, model: &str) -> Result<Resolved, BudgetError> {
        resolve(declared, Level::Atom, &self.settings, &[model])
    }

    /// Whether an exec atom's command at step `step` was ever admitted, so
    /// may have started: the ledger holds its work attempt. One that a cap
    /// refused, and that parked, never started. An admitted attempt still
    /// reserved belongs to a process that died with it, and is settled now,
    /// so its reservation is not held for good: a command uses no tokens
    /// and costs nothing, so that is all it spent, and its time is charged
    /// until its last heartbeat.
    ///
    /// That rests on the step running again only once the process that
    /// admitted the command is gone: a durable step runs in one process at
    /// a time, and a stopping process kills its commands before it exits,
    /// so a reserved attempt found here is no longer running.
    pub async fn command_admitted(&self, step: &StepInfo) -> anyhow::Result<bool> {
        let request = format!("{}:{}:0", step.workflow_id, step.step_id);
        let attempts = self.ledger.attempts(&step.workflow_id).await?;
        let mut admitted = false;
        for a in attempts
            .iter()
            .filter(|a| a.request == request && a.model == atomic_core::usage::WORK_MODEL)
        {
            admitted = true;
            if a.state == "reserved" {
                self.ledger
                    .settle(
                        &a.request,
                        a.attempt,
                        atomic_durable::usage::Settlement::Reconciled {
                            input_tokens: 0,
                            output_tokens: 0,
                            micro_usd: 0,
                        },
                    )
                    .await?;
            }
        }
        Ok(admitted)
    }

    /// The meter for the atom step `step`, with caps `atom`.
    pub fn meter(&self, step: &StepInfo, atom: &Resolved) -> Metering {
        self.meter_charged(step, step.step_id, atom)
    }

    /// As [`RunBudget::meter`], charging the atom allowance of the turn at
    /// `allowance` rather than `step`'s own: a review's repair rounds share
    /// the author's first turn's allowance, and its later verdicts the
    /// first verdict's. Each call is still its own ledger request, keyed by
    /// `step`.
    pub fn meter_charged(&self, step: &StepInfo, allowance: i32, atom: &Resolved) -> Metering {
        Metering::new(Arc::new(self.ledger_meter(step, allowance, atom)))
    }

    /// Meter one renderer turn against the run and the supplied stable atom
    /// position. Codex reserves its usual priced call bound, with graph and
    /// journal authority checked in the same transaction as that reservation.
    /// Use the runtime that owns this budget's ledger to fence the hosted
    /// dispatch. Inspect the handle after Codex returns for a typed refusal.
    pub fn renderer_meter(
        &self,
        step: &StepInfo,
        atom: &Resolved,
        authority: TurnAuthority,
        runtime: Arc<Durare>,
    ) -> (Metering, RendererAdmission) {
        let admission = RendererAdmission(Arc::new(Mutex::new(RendererAdmissionState::default())));
        let mut meter = self.ledger_meter(step, step.step_id, atom);
        meter.renderer = Some(RendererMeter {
            authority,
            runtime,
            admission: admission.clone(),
        });
        (Metering::new(Arc::new(meter)), admission)
    }

    fn ledger_meter(&self, step: &StepInfo, allowance: i32, atom: &Resolved) -> LedgerMeter {
        let run = step.workflow_id.as_str();
        LedgerMeter {
            ledger: self.ledger.clone(),
            settings: self.settings.clone(),
            run: run.to_owned(),
            step: step.step_id,
            chain: self
                .parents
                .iter()
                .cloned()
                .chain([
                    Scope::run(run, caps(&self.run)),
                    Scope::atom(run, allowance, caps(atom)),
                ])
                .collect(),
            dollar_capped: self.run.micro_usd.is_some() || atom.micro_usd.is_some(),
            renderer: None,
        }
    }
}

/// The authority decision made during a renderer turn's meter admission.
#[derive(Clone)]
pub struct RendererAdmission(Arc<Mutex<RendererAdmissionState>>);

#[derive(Default)]
struct RendererAdmissionState {
    used: bool,
    decline: Option<TurnDecline>,
    ticket: Option<(String, i64)>,
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    pending_handoff: Option<(String, String)>,
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    handling_grant_issued: bool,
}

struct RendererMeter {
    authority: TurnAuthority,
    runtime: Arc<Durare>,
    admission: RendererAdmission,
}

impl RendererAdmission {
    /// The graph or journal's refusal, if it declined the turn. A budget
    /// refusal is reported through the usual meter error.
    pub fn decline(&self) -> Option<TurnDecline> {
        self.0.lock().ok().and_then(|state| state.decline)
    }

    fn start(&self) -> Result<(), MeterError> {
        let mut state = self.0.lock().map_err(store)?;
        if state.used {
            return Err(MeterError::Unaccountable(
                "a renderer turn meter can admit only once".into(),
            ));
        }
        state.used = true;
        Ok(())
    }

    fn record_decline(&self, reason: TurnDecline) -> Result<(), MeterError> {
        self.0.lock().map_err(store)?.decline = Some(reason);
        Ok(())
    }

    fn record_ticket(&self, request: &str, attempt: i64) -> Result<(), MeterError> {
        self.0.lock().map_err(store)?.ticket = Some((request.to_owned(), attempt));
        Ok(())
    }

    fn check_ticket(&self, ticket: &Ticket) -> Result<(), MeterError> {
        let state = self.0.lock().map_err(store)?;
        if state.ticket.as_ref().is_none_or(|(request, attempt)| {
            request != &ticket.request || *attempt != ticket.attempt
        }) {
            return Err(MeterError::Unaccountable(
                "the dispatch ticket does not belong to this renderer turn meter".into(),
            ));
        }
        Ok(())
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    fn record_handoff(&self, thread_id: &str, input_id: &str) -> Result<(), MeterError> {
        self.0.lock().map_err(store)?.pending_handoff =
            Some((thread_id.to_owned(), input_id.to_owned()));
        Ok(())
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    fn issue_handling_grant(
        &self,
        ticket: &Ticket,
        thread_id: &str,
        input_id: &str,
    ) -> Result<(), MeterError> {
        self.check_ticket(ticket)?;
        let mut state = self.0.lock().map_err(store)?;
        if state
            .pending_handoff
            .as_ref()
            .is_none_or(|(thread, input)| thread != thread_id || input != input_id)
        {
            return Err(MeterError::Unaccountable(
                "the hosted handling grant requires the exact recorded turn handoff".into(),
            ));
        }
        if state.handling_grant_issued {
            return Err(MeterError::Unaccountable(
                "the hosted handling grant was already issued for this turn".into(),
            ));
        }
        state.handling_grant_issued = true;
        Ok(())
    }
}

/// One atom step's meter, or one guarded renderer turn's meter.
struct LedgerMeter {
    ledger: Ledger,
    settings: Arc<BudgetSettings>,
    run: String,
    step: i32,
    chain: Vec<Scope>,
    /// Whether a dollar cap applies: then every call must be priced.
    dollar_capped: bool,
    renderer: Option<RendererMeter>,
}

fn store(e: impl std::fmt::Display) -> MeterError {
    MeterError::Store(e.to_string())
}

impl LedgerMeter {
    /// A call to `model` that reported `reported` and may have a request in
    /// flight: charged the reported usage and that request, taken as one
    /// request's bound, or as `last`, the last request that reported, if
    /// that was larger.
    fn partial(&self, model: &str, reported: Usage, last: Option<Usage>) -> Settlement {
        let tokens = |v: i64| u64::try_from(v).unwrap_or(0);
        let bound = self.settings.reservation(model);
        let (last_tokens, last_micro) = last.map_or((0, 0), |l| {
            (
                tokens(l.input_tokens).saturating_add(tokens(l.output_tokens)),
                self.settings
                    .cost(model, tokens(l.input_tokens), tokens(l.output_tokens)),
            )
        });
        Settlement::Partial {
            input_tokens: reported.input_tokens,
            output_tokens: reported.output_tokens,
            micro_usd: int(self.settings.cost(
                model,
                tokens(reported.input_tokens),
                tokens(reported.output_tokens),
            )),
            in_flight: Charge {
                tokens: int(bound.tokens.max(last_tokens)),
                millis: 0,
                micro_usd: int(bound.micro_usd.max(last_micro)),
            },
        }
    }
}

impl LedgerMeter {
    /// Admit `call`, reserving `reserve` with the declared `maximum`, and
    /// hold it to what was reserved: `output_tokens` as its output limit,
    /// and its reserved time.
    async fn admit_reserving(
        &self,
        call: Call,
        reserve: Charge,
        maximum: Charge,
        turn: bool,
        output_tokens: Option<u64>,
    ) -> Result<Ticket, MeterError> {
        let request = Request {
            id: format!("{}:{}:{}", self.run, self.step, call.index),
            run: self.run.clone(),
            model: call.model.clone(),
            chain: self.chain.clone(),
            reserve,
            maximum,
            turn,
            longest: call
                .longest
                .map(|d| int(u64::try_from(d.as_millis()).unwrap_or(u64::MAX))),
        };
        let admission = if let Some(renderer) = &self.renderer {
            match renderer
                .authority
                .clone()
                .admit(&self.ledger, request)
                .await
                .map_err(store)?
            {
                GuardedAdmission::Ledger(admission) => admission,
                GuardedAdmission::Declined(reason) => {
                    renderer.admission.record_decline(reason)?;
                    return Err(MeterError::Unaccountable(format!(
                        "the renderer's turn authority declined admission ({reason:?})"
                    )));
                }
            }
        } else {
            self.ledger.admit(request).await.map_err(store)?
        };
        match admission {
            Admission::Admitted {
                request,
                attempt,
                millis,
                bounded_by,
            } => {
                if let Some(renderer) = &self.renderer {
                    renderer.admission.record_ticket(&request, attempt)?;
                }
                // While the call runs, it says so, so a call whose process
                // dies is charged no time past its last word.
                let admitted = Instant::now();
                beat(&self.ledger, &request, attempt, millis, admitted);
                // Admitted and reserved, and not yet dispatched.
                if atomic_durable::failpoints::armed() {
                    atomic_durable::failpoint(&format!("atom:after-admit:{request}"));
                }
                Ok(Ticket {
                    release: released(&request, attempt),
                    request,
                    attempt,
                    model: call.model,
                    admitted,
                    limit: Limit {
                        output_tokens,
                        // A request's own bound; for a turn or work, the
                        // active time it has left.
                        time: Some(Duration::from_millis(u64::try_from(millis).unwrap_or(0))),
                    },
                    bounded_by,
                })
            }
            Admission::Refused { reason, scope } => Err(Exhausted {
                reason,
                scope: Some(scope),
            }
            .into()),
        }
    }
}

impl Meter for LedgerMeter {
    fn admit(&self, call: Call) -> MeterFuture<'_, Ticket> {
        Box::pin(async move {
            if let Some(renderer) = &self.renderer {
                renderer.admission.start()?;
                if !call.turn || call.work {
                    return Err(MeterError::Unaccountable(
                        "a renderer turn meter can only admit a model turn".into(),
                    ));
                }
            }
            // Active work that is not a model call, such as an exec atom's
            // command: no tokens and no cost, and the active time the chain
            // has left, at least LEAST_WORK, as a turn takes.
            if call.work {
                let least = Charge {
                    tokens: 0,
                    millis: int(u64::try_from(LEAST_WORK.as_millis()).unwrap_or(500)),
                    micro_usd: 0,
                };
                return self.admit_reserving(call, least, least, true, None).await;
            }
            // A dollar cap can hold only over priced calls: a call to a model
            // the plan does not price, as when the model changed since the
            // budget was resolved, is not made.
            if self.dollar_capped && !self.settings.pricing.contains_key(&call.model) {
                return Err(MeterError::Unaccountable(format!(
                    "a dollar cap applies, and model {:?} has no price in the run's budget; \
                     the call is not made",
                    call.model
                )));
            }
            let bound = self.settings.reservation(&call.model);
            // The whole bound is reserved, and the call is held to it: its
            // output limit and its time are the bound's. Its input is what
            // the caller sends; where the caller can bound it, a request
            // larger than the bound's input is declared in the maximum, so
            // the excess the ledger records as possible is true.
            let whole = Charge {
                tokens: int(bound.tokens),
                millis: int(bound.millis),
                micro_usd: int(bound.micro_usd),
            };
            let input = call
                .input_bound
                .map_or(bound.input_tokens, |b| b.max(bound.input_tokens));
            let maximum = Charge {
                tokens: int(input.saturating_add(bound.output_tokens)),
                millis: whole.millis,
                micro_usd: int(self.settings.cost(&call.model, input, bound.output_tokens)),
            };
            let turn = call.turn;
            self.admit_reserving(call, whole, maximum, turn, Some(bound.output_tokens))
                .await
        })
    }

    fn before_turn_dispatch<'a>(
        &'a self,
        ticket: &'a Ticket,
        thread_id: &'a str,
        input_id: &'a str,
        known_unsent_retry: bool,
    ) -> MeterFuture<'a, ()> {
        Box::pin(async move {
            let Some(renderer) = &self.renderer else {
                return Ok(());
            };
            renderer.admission.check_ticket(ticket)?;
            if let Some(reason) = renderer
                .authority
                .begin_dispatch(
                    renderer.runtime.as_ref(),
                    &ticket.request,
                    ticket.attempt,
                    thread_id,
                    input_id,
                    known_unsent_retry,
                )
                .await
                .map_err(store)?
            {
                renderer.admission.record_decline(reason)?;
                return Err(MeterError::Unaccountable(format!(
                    "the renderer's turn authority declined hosted dispatch ({reason:?})"
                )));
            }
            #[cfg(all(unix, feature = "cold-retry-spike"))]
            renderer.admission.record_handoff(thread_id, input_id)?;
            Ok(())
        })
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    fn before_recorded_fork<'a>(
        &'a self,
        thread_id: &'a str,
        turn_id: &'a str,
        input_id: &'a str,
    ) -> MeterFuture<'a, ()> {
        Box::pin(async move {
            let renderer = self.renderer.as_ref().ok_or_else(|| {
                MeterError::Unaccountable("a recorded fork requires renderer turn authority".into())
            })?;
            renderer
                .authority
                .authorize_recorded_fork(renderer.runtime.as_ref(), thread_id, turn_id, input_id)
                .await
                .map_err(store)
        })
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    fn turn_dispatch_grant(
        &self,
        ticket: &Ticket,
        thread_id: &str,
        input_id: &str,
    ) -> Result<Option<TurnDispatchGrant>, MeterError> {
        let Some(renderer) = &self.renderer else {
            return Ok(None);
        };
        renderer
            .admission
            .issue_handling_grant(ticket, thread_id, input_id)?;
        let admission = renderer.admission.clone();
        let authority = renderer.authority.clone();
        let runtime = renderer.runtime.clone();
        let (request, attempt) = (ticket.request.clone(), ticket.attempt);
        let (admitted_at, reserved_time) = (ticket.admitted, ticket.limit.time);
        let (thread_id, input_id) = (thread_id.to_owned(), input_id.to_owned());
        Ok(Some(Box::new(move || {
            Box::pin(async move {
                if let Some(reason) = authority
                    .validate_pending_dispatch(
                        runtime.as_ref(),
                        &request,
                        attempt,
                        &thread_id,
                        &input_id,
                    )
                    .await
                    .map_err(store)?
                {
                    admission.record_decline(reason)?;
                    return Err(MeterError::Unaccountable(format!(
                        "the renderer's turn authority declined hosted handling ({reason:?})"
                    )));
                }
                if reserved_time.is_some_and(|limit| admitted_at.elapsed() >= limit) {
                    return Err(MeterError::Unaccountable(
                        "the hosted turn reservation expired before server handling".into(),
                    ));
                }
                Ok(())
            })
        })))
    }

    fn progress<'a>(&'a self, ticket: &'a Ticket, outcome: Outcome) -> MeterFuture<'a, ()> {
        Box::pin(async move {
            let Outcome::Partial { reported, last } = outcome else {
                return Ok(());
            };
            let how = self.partial(&ticket.model, reported, last);
            self.ledger
                .progress(&ticket.request, ticket.attempt, how)
                .await
                .map_err(store)?;
            Ok(())
        })
    }

    fn settle(&self, ticket: Ticket, outcome: Outcome) -> MeterFuture<'_, ()> {
        Box::pin(async move {
            ended(&ticket.request, ticket.attempt);
            let mut outcome = outcome;
            if matches!(outcome, Outcome::Unknown | Outcome::NotDispatched)
                && let Some(renderer) = &self.renderer
            {
                match renderer
                    .authority
                    .release_undispatched(
                        renderer.runtime.as_ref(),
                        &ticket.request,
                        ticket.attempt,
                    )
                    .await
                {
                    Ok(true) => return Ok(()),
                    Ok(false) | Err(atomic_durable::DurableError::Parked { .. }) => {
                        outcome = Outcome::Unknown;
                    }
                    Err(error) => return Err(store(error)),
                }
            }
            let how = match outcome {
                Outcome::Reported(usage) => {
                    let tokens = |v: i64| u64::try_from(v).unwrap_or(0);
                    let cost = self.settings.cost(
                        &ticket.model,
                        tokens(usage.input_tokens),
                        tokens(usage.output_tokens),
                    );
                    Settlement::Reported {
                        input_tokens: usage.input_tokens,
                        output_tokens: usage.output_tokens,
                        millis: i64::try_from(ticket.admitted.elapsed().as_millis())
                            .unwrap_or(i64::MAX),
                        micro_usd: int(cost),
                    }
                }
                Outcome::Unknown => Settlement::Unknown,
                Outcome::Partial { reported, last } => self.partial(&ticket.model, reported, last),
                Outcome::NotDispatched => Settlement::NotDispatched,
            };
            // The active time it took, as this process measured it: a
            // machine that slept meanwhile is not charged the sleep.
            self.ledger
                .settle_measured(
                    &ticket.request,
                    ticket.attempt,
                    how,
                    active(ticket.admitted),
                )
                .await
                .map_err(store)?;
            // Mid-atom: the call is made and settled, and the atom's turn
            // goes on.
            if atomic_durable::failpoints::armed() {
                atomic_durable::failpoint(&format!("atom:after-call:{}", ticket.request));
            }
            Ok(())
        })
    }
}

/// The calls this process has admitted and not yet settled, by request and
/// attempt: the ledger each is journaled in, its heartbeat, and when it was
/// admitted.
type InFlight = HashMap<(String, i64), (Ledger, tokio::task::AbortHandle, Instant)>;

static IN_FLIGHT: LazyLock<Mutex<InFlight>> = LazyLock::new(Mutex::default);

/// The active milliseconds since `admitted`, on the monotonic clock, which
/// on Linux and macOS does not run while the machine sleeps.
fn active(admitted: Instant) -> i64 {
    i64::try_from(admitted.elapsed().as_millis()).unwrap_or(i64::MAX)
}

/// Start the heartbeat of attempt `attempt` at `request`, admitted at
/// `admitted` and reserving `millis`: every [`heartbeat_every`] of it until
/// it settles or its ticket is dropped, and never past its reservation.
fn beat(ledger: &Ledger, request: &str, attempt: i64, millis: i64, admitted: Instant) {
    let every = Duration::from_millis(u64::try_from(heartbeat_every(millis)).unwrap_or(5_000));
    let until = admitted + Duration::from_millis(u64::try_from(millis).unwrap_or(0)) + every;
    let (beating, id) = (ledger.clone(), request.to_owned());
    let task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            if Instant::now() > until {
                return;
            }
            // A missed heartbeat is not tried again: if the process then
            // dies, the call is charged only until a beat after the last
            // one recorded, less than it ran.
            let _ = beating.heartbeat(&id, attempt, active(admitted)).await;
        }
    });
    if let Ok(mut calls) = IN_FLIGHT.lock() {
        calls.insert(
            (request.to_owned(), attempt),
            (ledger.clone(), task.abort_handle(), admitted),
        );
    }
}

/// What a ticket for attempt `attempt` at `request` does if it is dropped
/// unsettled, as when the task holding it panics: its call has ended, so
/// its heartbeat stops and it is no longer in flight. Its attempt stays
/// reserved, and is charged until a beat after its last heartbeat when it
/// is found.
fn released(request: &str, attempt: i64) -> Release {
    let request = request.to_owned();
    Release::new(move || ended(&request, attempt))
}

/// The call of attempt `attempt` at `request` ended: stop its heartbeat.
fn ended(request: &str, attempt: i64) {
    let call = IN_FLIGHT
        .lock()
        .ok()
        .and_then(|mut calls| calls.remove(&(request.to_owned(), attempt)));
    if let Some((_, heartbeat, _)) = call {
        heartbeat.abort();
    }
}

/// Settle every call this process has in flight as interrupted, for a
/// process that is stopping: each is charged the time it ran, and its tokens
/// and dollars stay at their bound, or at what a turn recorded it had
/// reported so far and one request in flight, if that is more. Returns how
/// many there were.
pub async fn interrupt_in_flight() -> usize {
    let calls: Vec<_> = IN_FLIGHT
        .lock()
        .map(|mut calls| calls.drain().collect())
        .unwrap_or_default();
    let n = calls.len();
    for ((request, attempt), (ledger, heartbeat, admitted)) in calls {
        heartbeat.abort();
        let _ = ledger.interrupt(&request, attempt, active(admitted)).await;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    fn priced(input: f64, output: f64) -> Price {
        Price {
            input_usd_per_mtok: input,
            output_usd_per_mtok: output,
            max_input_tokens: None,
            max_output_tokens: None,
        }
    }

    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn renderer_turn(
        paused: bool,
    ) -> (
        Scratch,
        Arc<Durare>,
        StepInfo,
        TurnAuthority,
        atomic_graph::store::Lease,
    ) {
        use atomic_durable::{DurableRuntime, StepRecord, renderer_journal::Projection};
        use atomic_graph::{
            renderer_admission::advance_journal_head,
            sqlite::SqliteStore,
            store::{Actor, Draft, GraphStore},
        };
        use serde_json::json;
        use std::time::SystemTime;

        let run = format!(
            "renderer-meter-{:016x}",
            getrandom::u64().expect("fixture ID")
        );
        let scratch = Scratch(std::env::temp_dir().join(&run));
        std::fs::create_dir(&scratch.0).expect("fixture directory");
        let db = scratch.0.join("meter.sqlite");
        let graph = SqliteStore::open(&db, SystemTime::now).expect("open graph");
        graph
            .create_item(
                Actor::agent("fixture"),
                "create".into(),
                Draft::new(&run, "Renderer turn"),
            )
            .await
            .expect("create graph item");
        let lease = graph
            .claim(
                Actor::agent("fixture"),
                "fixture".into(),
                run.clone(),
                Duration::from_secs(60),
            )
            .await
            .expect("claim graph item")
            .expect("current lease");
        let runtime = Arc::new(Durare::sqlite(&db).await.expect("open the usage ledger"));
        let agent = json!({"model": "m", "instructions": "Use the fixture"});
        let mut entries = vec![
            json!({"journal": run, "seq": 1, "kind": "read", "epoch": lease.epoch,
                "key": [{"name": run}, {"name": "coder"}, {"name": "$thread"}],
                "payload": {"value": agent}}),
            json!({"journal": run, "seq": 2, "kind": "read", "epoch": lease.epoch,
                "key": [{"name": run}, {"name": "coder"}, {"name": "$input", "id": "1"}],
                "payload": {"value": {"input": "work", "reserveTokens": 150}}}),
        ];
        if paused {
            entries.push(
                json!({"journal": run, "seq": 3, "kind": "command", "epoch": lease.epoch,
                "key": [{"name": run}],
                "payload": {"command": "pause", "from": "operator"}}),
            );
        }
        let output: Vec<_> = entries
            .into_iter()
            .map(|entry| json!({"entry": entry, "existing": false}))
            .collect();
        let projection = Projection::from_steps(
            &run,
            &[StepRecord {
                step_id: 2,
                name: "renderer-append".into(),
                child_workflow_id: None,
                output: Some(json!({"entries": output})),
                error: None,
                started_at: None,
                completed_at: None,
            }],
            "renderer-append",
        )
        .expect("ordered fixture projection");
        let head = projection.head();
        let claim = lease.clone();
        let journal = run.clone();
        runtime
            .control_transaction(move |mut tx| {
                let (claim, journal) = (claim.clone(), journal.clone());
                Box::pin(
                    async move { advance_journal_head(&mut tx, &claim, &journal, 0, head).await },
                )
            })
            .await
            .expect("seed the committed cursor");

        let params = json!({"journal": run, "epoch": lease.epoch,
            "key": [{"name": run}, {"name": "coder"}, {"name": "$turn", "id": "1"}],
            "agent": agent, "input": "work", "reserveTokens": 150,
        });
        let authority = TurnAuthority::new(lease.clone(), run.clone(), projection, params)
            .expect("renderer turn authority");
        let step = StepInfo {
            workflow_id: run,
            step_id: 2,
        };
        (scratch, runtime, step, authority, lease)
    }

    fn renderer_budget(runtime: &Durare) -> (RunBudget, Resolved, Call) {
        use atomic_durable::DurableRuntime;

        let mut settings = BudgetSettings {
            call: CallBound {
                input_tokens: 100,
                output_tokens: 50,
                minutes: 0.01,
            },
            ..BudgetSettings::default()
        };
        settings.pricing.insert("m".into(), priced(2.0, 3.0));
        let declared = Budget {
            micro_usd: Some(1_000_000),
            ..Budget::default()
        };
        let budget = RunBudget::new(runtime.ledger(), Arc::new(settings), &declared, &["m"])
            .expect("resolve priced run budget");
        let atom = budget
            .atom(&declared, "m")
            .expect("resolve priced atom budget");
        let call = Call {
            index: 0,
            model: "m".into(),
            input_bound: Some(150),
            turn: true,
            work: false,
            longest: Some(Duration::from_secs(2)),
        };
        (budget, atom, call)
    }

    #[tokio::test]
    async fn guarded_meter_reserves_one_priced_ticket_and_settles_it() {
        use atomic_durable::DurableRuntime;

        let (_scratch, runtime, step, authority, _lease) = renderer_turn(false).await;
        let (budget, atom, call) = renderer_budget(&runtime);
        let (meter, decision) = budget.renderer_meter(&step, &atom, authority, runtime.clone());
        let duplicate = meter.clone();
        let (first, second) = tokio::join!(meter.admit(call.clone()), duplicate.admit(call));
        let admitted = match (first, second) {
            (Ok(admitted), Err(MeterError::Unaccountable(message)))
            | (Err(MeterError::Unaccountable(message)), Ok(admitted)) => {
                assert!(message.contains("admit only once"));
                admitted
            }
            other => panic!("one ticket and refusal expected: {other:?}"),
        };
        let (ticket, limit) = admitted;
        let ticket = ticket.expect("guarded ledger ticket");
        assert_eq!(decision.decline(), None);
        assert_eq!(
            limit,
            Limit {
                output_tokens: Some(50),
                time: Some(Duration::from_secs(2))
            }
        );
        assert!(ticket.request.starts_with("renderer-turn:"));
        assert_eq!(ticket.attempt, 1);

        let ledger = runtime.ledger();
        let attempts = ledger
            .attempts(&step.workflow_id)
            .await
            .expect("guarded attempt");
        let [reserved] = attempts.as_slice() else {
            panic!("expected one reservation: {attempts:?}")
        };
        assert_eq!(reserved.request, ticket.request);
        assert_eq!(
            reserved.reserved,
            Charge {
                tokens: 150,
                millis: 2_000,
                micro_usd: 350
            }
        );
        assert_eq!(reserved.maximum.tokens, 200);
        assert_eq!(reserved.maximum.micro_usd, 450);

        meter
            .progress(
                Some(&ticket),
                Outcome::Partial {
                    reported: Usage {
                        input_tokens: 17,
                        output_tokens: 9,
                    },
                    last: None,
                },
            )
            .await
            .expect("record progress for the guarded ticket");
        let progress = ledger
            .attempts(&step.workflow_id)
            .await
            .expect("guarded progress");
        assert_eq!(progress[0].state, "reserved");
        assert_eq!(progress[0].usage, Some((17, 9)));
        assert_eq!(progress[0].charged.tokens, 176);
        assert_eq!(progress[0].charged.micro_usd, 411);

        meter
            .settle(
                Some(ticket),
                Outcome::Reported(Usage {
                    input_tokens: 17,
                    output_tokens: 9,
                }),
            )
            .await
            .expect("settle the guarded ticket");
        let attempts = ledger
            .attempts(&step.workflow_id)
            .await
            .expect("settled attempt");
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].state, "settled");
        assert_eq!(attempts[0].usage, Some((17, 9)));
        assert_eq!(attempts[0].charged.tokens, 26);
        assert_eq!(attempts[0].charged.micro_usd, 61);
    }

    #[tokio::test]
    async fn a_guarded_meter_exposes_its_typed_pause_without_reserving_usage() {
        use atomic_durable::DurableRuntime;

        let (_scratch, runtime, step, authority, _lease) = renderer_turn(true).await;
        let (budget, atom, call) = renderer_budget(&runtime);
        let (meter, decision) = budget.renderer_meter(&step, &atom, authority, runtime.clone());
        assert!(matches!(
            meter.admit(call.clone()).await,
            Err(MeterError::Unaccountable(_))
        ));
        assert_eq!(decision.decline(), Some(TurnDecline::Paused(3)));
        assert!(
            matches!(meter.admit(call).await, Err(MeterError::Unaccountable(message)) if message.contains("admit only once"))
        );
        assert_eq!(decision.decline(), Some(TurnDecline::Paused(3)));
        assert!(
            runtime
                .ledger()
                .attempts(&step.workflow_id)
                .await
                .expect("ledger")
                .is_empty()
        );
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    #[tokio::test]
    async fn a_hosted_handling_grant_rechecks_the_same_pending_turn_once() {
        use atomic_durable::DurableRuntime;
        use atomic_graph::{
            renderer_admission::{DispatchState, advance_journal_head},
            sqlite::SqliteStore,
            store::{Actor, GraphStore},
        };
        use std::time::SystemTime;

        #[derive(Clone, Copy, Debug)]
        enum Boundary {
            Current,
            HeadAdvanced,
            ClaimReplaced,
            ReservationSettled,
        }

        for boundary in [
            Boundary::Current,
            Boundary::HeadAdvanced,
            Boundary::ClaimReplaced,
            Boundary::ReservationSettled,
        ] {
            let (scratch, runtime, step, authority, lease) = renderer_turn(false).await;
            let (budget, atom, mut call) = renderer_budget(&runtime);
            call.longest = Some(Duration::from_secs(30));
            let decision =
                RendererAdmission(Arc::new(Mutex::new(RendererAdmissionState::default())));
            let mut meter = budget.ledger_meter(&step, step.step_id, &atom);
            meter.renderer = Some(RendererMeter {
                authority: authority.clone(),
                runtime: runtime.clone(),
                admission: decision.clone(),
            });
            let ticket = meter
                .admit(call)
                .await
                .expect("reserve the real renderer turn");
            assert!(
                meter
                    .turn_dispatch_grant(&ticket, "thread", "input")
                    .is_err()
            );
            meter
                .before_turn_dispatch(&ticket, "thread", "input", false)
                .await
                .expect("keep the exact MayHaveSent before enqueue");
            let pending = Some(DispatchState::MayHaveSent {
                attempt: ticket.attempt,
                thread_id: "thread".into(),
                input_id: "input".into(),
            });
            assert_eq!(
                authority
                    .dispatch_state(runtime.as_ref())
                    .await
                    .expect("handoff state"),
                pending
            );
            assert!(
                meter
                    .turn_dispatch_grant(&ticket, "other-thread", "input")
                    .is_err()
            );
            assert!(
                meter
                    .turn_dispatch_grant(&ticket, "thread", "other-input")
                    .is_err()
            );
            let mut wrong_attempt = ticket.clone();
            wrong_attempt.attempt += 1;
            assert!(
                meter
                    .turn_dispatch_grant(&wrong_attempt, "thread", "input")
                    .is_err()
            );
            let grant = meter
                .turn_dispatch_grant(&ticket, "thread", "input")
                .expect("mint only the exact handoff's grant")
                .expect("renderer handling is guarded");
            assert!(
                meter
                    .turn_dispatch_grant(&ticket, "thread", "input")
                    .is_err()
            );

            match boundary {
                Boundary::Current => (),
                Boundary::HeadAdvanced => runtime
                    .control_transaction(move |mut tx| {
                        let lease = lease.clone();
                        Box::pin(async move {
                            advance_journal_head(&mut tx, &lease, &lease.item_id, 2, 3).await
                        })
                    })
                    .await
                    .expect("advance the journal while the turn is queued"),
                Boundary::ClaimReplaced => {
                    let graph = SqliteStore::open(&scratch.0.join("meter.sqlite"), || {
                        SystemTime::now() + Duration::from_secs(61)
                    })
                    .expect("open the same graph with the advanced clock");
                    let replacement = graph
                        .claim(
                            Actor::agent("replacement"),
                            "replacement".into(),
                            step.workflow_id.clone(),
                            Duration::from_secs(60),
                        )
                        .await
                        .expect("reclaim after expiry")
                        .expect("replacement claim");
                    assert!(replacement.epoch > lease.epoch);
                }
                Boundary::ReservationSettled => meter
                    .settle(ticket.clone(), Outcome::Unknown)
                    .await
                    .expect("settle an already queued usage attempt conservatively"),
            }
            let result = grant().await;
            match boundary {
                Boundary::Current => result.expect("the live exact attempt may be handled"),
                Boundary::HeadAdvanced => {
                    assert!(matches!(result, Err(MeterError::Unaccountable(_))));
                    assert_eq!(decision.decline(), Some(TurnDecline::Refold));
                }
                Boundary::ClaimReplaced => assert!(
                    matches!(result, Err(MeterError::Store(message)) if message.contains("taken over"))
                ),
                Boundary::ReservationSettled => assert!(
                    matches!(result, Err(MeterError::Store(message)) if message.contains("no live dispatch reservation"))
                ),
            }
            assert!(
                meter
                    .turn_dispatch_grant(&ticket, "thread", "input")
                    .is_err(),
                "consumption in {boundary:?} never authorizes another request"
            );
            if !matches!(boundary, Boundary::ClaimReplaced) {
                assert_eq!(
                    authority
                        .dispatch_state(runtime.as_ref())
                        .await
                        .expect("handoff state"),
                    pending,
                    "handling in {boundary:?} must leave the possible-send marker unchanged"
                );
            }
        }
    }

    /// A plan's prices are held to the table here: none below it, and under
    /// a dollar ceiling, none the table does not price, priced or called.
    #[test]
    fn a_plans_prices_are_held_to_the_table_here() {
        let mut ours = BudgetSettings::default();
        ours.pricing.insert("m".into(), priced(1.0, 2.0));
        let plan = BudgetPlan::resolve(
            &ours,
            &Budget::default(),
            &[("a", &Budget::default(), "m")],
            &[],
        )
        .expect("resolves");
        assert_eq!(plan.priced_no_lower(&ours), Ok(()));

        let mut cheaper = plan.clone();
        cheaper.pricing.get_mut("m").expect("m").output_usd_per_mtok = 1.0;
        assert_eq!(
            cheaper.priced_no_lower(&ours),
            Err("the price of m: its output_usd_per_mtok (1) is below your price of 2".into())
        );

        // Under a dollar ceiling, a model the table here does not price.
        let mut capped = BudgetSettings::default();
        capped.ceilings.workflow.cost_usd = Some(1.0);
        assert_eq!(
            plan.priced_no_lower(&capped),
            Err(
                "the price of m: your price table has none for it, under your own dollar cap"
                    .into()
            )
        );
        let mut unpriced = plan.clone();
        unpriced.pricing.clear();
        assert_eq!(
            unpriced.priced_no_lower(&capped),
            Err(
                "the run calls m, which your price table does not price, under your own dollar \
                 cap"
                .into()
            )
        );
        // With no dollar ceiling, a model the table here does not price is
        // the plan's to price.
        assert_eq!(unpriced.priced_no_lower(&BudgetSettings::default()), Ok(()));
    }

    #[test]
    fn a_graph_route_to_an_unpriced_model_cannot_evade_a_dollar_cap() {
        let mut settings = BudgetSettings::default();
        settings.ceilings.workflow.cost_usd = Some(1.0);
        settings.pricing.insert("priced".into(), priced(1.0, 2.0));
        let budget = Budget::default();
        let atoms = [("author", &budget)];
        let error =
            BudgetPlan::resolve_routed(&settings, &budget, &atoms, &[], &["priced", "unpriced"])
                .expect_err("every route must be priced under a dollar cap");
        assert!(error.1.to_string().contains("unpriced"), "{error:?}");

        settings.pricing.insert("unpriced".into(), priced(0.0, 0.0));
        let plan =
            BudgetPlan::resolve_routed(&settings, &budget, &atoms, &[], &["priced", "unpriced"])
                .expect("all options priced");
        assert_eq!(plan.routed_models["author"], ["priced", "unpriced"]);
        assert!(plan.pricing.contains_key("unpriced"));
        assert_eq!(plan.validate(), Ok(()));
        let mut changed = plan.clone();
        changed.pricing.remove("unpriced");
        assert!(changed.validate().is_err());
    }
}
