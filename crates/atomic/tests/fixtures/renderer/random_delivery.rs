// SPDX-License-Identifier: Apache-2.0

use super::{DeliverySeed, LAYOUT_VERSION, RUN, command, gate, seed_delivery_command, success};
use atomic_durable::{Database, DurableRuntime, Durare};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use tokio::process::{Child, Command as AsyncCommand};

const SLOTS: [&str; 3] = ["push", "pull_request", "enqueue"];
const SEED: u64 = 0x414b_111d_cd80_9a61;
const KILLS: usize = 100;
const WIDTH: usize = 4;
const COMMAND_LIMIT: Duration = Duration::from_secs(15);
const CAMPAIGN_LIMIT: Duration = Duration::from_secs(240);

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!(
                "could not remove delivery fixture {}: {error}",
                self.0.display()
            );
        }
    }
}

fn start(mut command: Command) -> Child {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    AsyncCommand::from(command)
        .kill_on_drop(true)
        .spawn()
        .expect("start isolated delivery command")
}

async fn output(child: Child) -> Output {
    tokio::time::timeout(COMMAND_LIMIT, child.wait_with_output())
        .await
        .expect("delivery command exceeded its deadline")
        .expect("reap delivery command")
}

fn atomic(root: &Path, args: &[&str]) -> Child {
    let mut child = command(root, Path::new(env!("CARGO_BIN_EXE_atomic")));
    child
        .env_remove("ATOMIC_FAILPOINT_LOG")
        .env_remove("ATOMIC_FAILPOINT_PANIC")
        .arg("--json")
        .args(args);
    start(child)
}

async fn resume(root: &Path) -> Value {
    serde_json::from_slice(&success(
        output(atomic(root, &["delivery", "resume", RUN])).await,
    ))
    .expect("decode delivery resume result")
}

fn install_timing_adapter(dir: &Path, selected: &str) {
    fs::remove_file(dir.join("drop-response-push")).expect("enable push response");
    fs::remove_file(dir.join("unreadable-push")).expect("enable push inspection");
    let adapter = dir.join("adapter");
    fs::rename(&adapter, dir.join("counting-provider.py"))
        .expect("retain the existing fake provider");
    fs::write(&adapter, include_bytes!("random_delivery_provider.py"))
        .expect("install timing wrapper");
    fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700))
        .expect("make timing wrapper executable");
    fs::write(dir.join("interrupt-slot"), selected).expect("choose the provider slot to pause");
}

async fn provider_started(dir: &Path, child: &mut Child) {
    tokio::time::timeout(COMMAND_LIMIT, async {
        while !dir.join("paused-provider.ready").is_file() {
            assert!(
                child.try_wait().expect("inspect waiting CLI").is_none(),
                "delivery CLI exited before reaching the provider"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("delivery CLI never reached the selected provider operation");
}

async fn kill_during_delivery(root: &Path, dir: &Path, delay: Duration) {
    let mut victim = atomic(root, &["delivery", "resume", RUN]);
    provider_started(dir, &mut victim).await;
    tokio::time::sleep(delay).await;
    assert!(
        victim
            .try_wait()
            .expect("inspect CLI before SIGKILL")
            .is_none(),
        "refuse to count an exited process as killed"
    );
    victim.start_kill().expect("SIGKILL the live delivery CLI");
    let ended = output(victim).await;
    assert_eq!(ended.status.signal(), Some(libc::SIGKILL), "{ended:?}");

    // Wait for the selected adapter to relinquish the lock it held across the
    // fake mutation. Recovery therefore sees stable provider state even when
    // the parent and provider were killed during the same scheduling interval.
    let lock = fs::File::open(dir.join("paused-provider.lock")).expect("open the provider lock");
    tokio::time::timeout(COMMAND_LIMIT, async {
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(fs::TryLockError::WouldBlock) => {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                Err(fs::TryLockError::Error(error)) => panic!("lock provider: {error}"),
            }
        }
    })
    .await
    .expect("interrupted provider did not stop");
    fs::remove_file(dir.join("interrupt-slot")).expect("disable the wrapper pause for recovery");
}

fn wire_applies(dir: &Path) -> Vec<Value> {
    fs::read_to_string(dir.join("wire-applies.ndjson"))
        .expect("read provider wire arrivals")
        .lines()
        .map(|line| serde_json::from_str(line).expect("decode provider wire arrival"))
        .collect()
}

#[derive(Debug, PartialEq)]
struct DeliveryIntent {
    key: String,
    receipt: Option<String>,
    plan: String,
    gate: String,
}

async fn delivery_intents(runtime: &Durare) -> Vec<DeliveryIntent> {
    runtime
        .read_transaction(|mut tx| {
            Box::pin(async move {
                tx.query_all(
                    "SELECT provider_key, receipt, plan, gate_id FROM atomic_delivery_effects",
                    &[],
                )
                .await?
                .into_iter()
                .map(|row| {
                    Ok(DeliveryIntent {
                        key: row.text("provider_key")?,
                        receipt: row.text_opt("receipt")?,
                        plan: row.text("plan")?,
                        gate: row.text("gate_id")?,
                    })
                })
                .collect()
            })
        })
        .await
        .expect("read durable intents and receipts")
}

struct ApprovedFixture {
    runtime: Durare,
    gate: gate::Gate,
    dir: PathBuf,
    root: Fixture,
}

async fn approved_fixture() -> ApprovedFixture {
    let (root, seed) = seed_delivery_command(DeliverySeed::Renderer);
    let fixture = Fixture(root);
    let root = &fixture.0;
    success(output(start(seed)).await);
    let id = fs::read_to_string(root.join("state-id")).expect("read the seeded project ID");
    let private = root.join("state/private").join(&id);
    let dir = private.join("delivery");
    let runtime = Durare::open(
        &Database::Sqlite(private.join("atomic.db")),
        None,
        LAYOUT_VERSION,
        &format!("project/{id}"),
    )
    .await
    .expect("open the seeded Durare project");
    let waiting = resume(root).await;
    let gate = waiting["gate"]
        .as_str()
        .expect("delivery is waiting for the human gate");
    let approved = gate::find(&runtime, gate)
        .await
        .expect("query the seeded human gate")
        .expect("find the seeded human gate");
    assert!(
        !dir.join("remote-state.json").exists(),
        "effect ran without approval"
    );
    success(
        output(atomic(
            root,
            &["gates", "approve", gate, "--command-id", "approve-delivery"],
        ))
        .await,
    );
    ApprovedFixture {
        runtime,
        gate: approved,
        dir,
        root: fixture,
    }
}

async fn trial(selected: usize, delay: Duration) -> bool {
    let fixture = approved_fixture().await;
    let root = &fixture.root.0;
    let dir = &fixture.dir;
    let runtime = &fixture.runtime;
    let approved = &fixture.gate;
    let gate = &approved.id;
    install_timing_adapter(dir, SLOTS[selected]);

    kill_during_delivery(root, dir, delay).await;
    let before_resume = wire_applies(dir);
    assert_eq!(
        before_resume.len(),
        selected + 1,
        "the kill occurred at the selected provider operation"
    );
    let recovered = resume(root).await;
    let parked = recovered["status"] == "outcome_unknown";
    let applied = if parked {
        assert!(
            recovered["park"].as_str().is_some(),
            "an uncertain effect must be parked"
        );
        selected
    } else {
        assert_eq!(
            recovered["effects"].as_array().map(Vec::len),
            Some(SLOTS.len()),
            "{recovered}"
        );
        SLOTS.len()
    };
    let calls = wire_applies(dir);
    let expected_calls = if parked { selected + 1 } else { SLOTS.len() };
    assert_eq!(
        calls.len(),
        expected_calls,
        "duplicates or missing provider calls: {calls:?}"
    );
    assert_eq!(&calls[..before_resume.len()], before_resume.as_slice());
    let provider: Value = serde_json::from_slice(
        &fs::read(dir.join("remote-state.json")).expect("read the fake provider state"),
    )
    .expect("decode the fake provider state");
    let expected_counts = Value::Object(
        SLOTS[..applied]
            .iter()
            .map(|slot| ((*slot).to_owned(), json!(1)))
            .collect(),
    );
    assert_eq!(provider["apply_calls"], expected_counts);
    assert_eq!(provider["mutations"], expected_counts);
    assert_eq!(
        provider["keys"].as_object().map(|keys| keys.len()),
        Some(applied)
    );

    let rows = delivery_intents(runtime).await;
    assert_eq!(rows.len(), expected_calls);
    for (index, request) in calls.iter().enumerate() {
        let slot = SLOTS[index];
        let key = request["key"].as_str().expect("provider operation key");
        assert_eq!(request["slot"], slot);
        assert_eq!(request["request"], approved.show[slot]);
        let intent = rows
            .iter()
            .find(|row| row.key == key)
            .expect("match the original provider key to its ledger row");
        assert_eq!(&intent.gate, gate);
        assert_eq!(
            serde_json::from_str::<Value>(&intent.plan).expect("decode frozen delivery plan"),
            approved.show
        );
        if index < applied {
            assert_eq!(
                provider["keys"][key],
                json!([slot, request["request"], request["number"]])
            );
            let receipt: Value = serde_json::from_str(
                intent
                    .receipt
                    .as_deref()
                    .expect("applied operation receipt"),
            )
            .expect("decode durable receipt");
            if !parked {
                assert_eq!(
                    recovered["effects"][index],
                    json!({"slot": slot, "receipt": receipt})
                );
            }
        } else {
            assert!(
                intent.receipt.is_none(),
                "an unconfirmed mutation obtained a receipt"
            );
        }
    }

    assert_eq!(
        resume(root).await,
        recovered,
        "a second resume must reproduce the terminal result or park"
    );
    assert_eq!(
        wire_applies(dir),
        calls,
        "a second resume must not issue another provider Apply"
    );
    parked
}

fn signal_cli(pid: u32, signal: libc::c_int) {
    let pid = libc::pid_t::try_from(pid).expect("delivery CLI pid fits pid_t");
    // SAFETY: the caller owns the live subprocess with this pid.
    #[allow(unsafe_code)]
    let sent = unsafe { libc::kill(pid, signal) };
    assert_eq!(
        sent,
        0,
        "signal delivery CLI: {}",
        std::io::Error::last_os_error()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivery_resume_is_refused_while_the_live_holder_waits_at_the_provider() {
    let fixture = approved_fixture().await;
    let root = &fixture.root.0;
    let dir = &fixture.dir;
    install_timing_adapter(dir, "push");
    fs::write(dir.join("pause-before-mutation"), "").expect("pause the selected provider request");

    // kill_on_drop also cleans up a stopped child if an assertion fails.
    let mut holder = atomic(root, &["delivery", "resume", RUN]);
    provider_started(dir, &mut holder).await;
    let pid = holder.id().expect("live delivery CLI");
    signal_cli(pid, libc::SIGSTOP);
    tokio::time::timeout(Duration::from_secs(5), async {
        let status = format!("/proc/{pid}/status");
        loop {
            let stopped = fs::read_to_string(&status)
                .expect("read original CLI status")
                .lines()
                .any(|line| {
                    line.starts_with("State:") && line.split_whitespace().nth(1) == Some("T")
                });
            if stopped {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("wait until the first CLI is stopped");

    let calls = wire_applies(dir);
    let [push] = calls.as_slice() else {
        panic!("the first CLI must have issued exactly one Apply")
    };
    assert_eq!(push["slot"], "push");
    assert_eq!(push["request"], fixture.gate.show["push"]);
    let intents = delivery_intents(&fixture.runtime).await;
    let [intent] = intents.as_slice() else {
        panic!("expected one pending delivery intent")
    };
    assert_eq!(push["key"], intent.key);
    assert_eq!(intent.gate, fixture.gate.id);
    assert_eq!(
        serde_json::from_str::<Value>(&intent.plan).expect("decode the intent plan"),
        fixture.gate.show
    );
    assert!(intent.receipt.is_none());
    assert!(
        !dir.join("remote-state.json").exists(),
        "the paused provider has yet to mutate"
    );

    let refused = output(atomic(root, &["delivery", "resume", RUN])).await;
    assert!(
        !refused.status.success(),
        "the competing CLI must not resume the delivery"
    );
    let refusal: Value =
        serde_json::from_slice(&refused.stdout).expect("decode competing CLI error");
    assert_eq!(refusal["error"]["kind"], "runtime.busy");
    assert!(
        refusal["error"]["description"].as_str().is_some_and(
            |description| description.contains(&format!("pid {pid} (atomic delivery)"))
        ),
        "{refused:?}"
    );
    assert_eq!(wire_applies(dir), calls);
    assert_eq!(delivery_intents(&fixture.runtime).await, intents);
    assert!(
        !dir.join("remote-state.json").exists(),
        "the rejected CLI caused no provider operation"
    );

    signal_cli(pid, libc::SIGCONT);
    fs::write(dir.join("release-paused-provider"), "")
        .expect("allow the original request to apply");
    let finished: Value =
        serde_json::from_slice(&success(output(holder).await)).expect("decode original CLI result");
    let effects = finished["effects"]
        .as_array()
        .expect("original CLI completes delivery");
    assert_eq!(effects.len(), SLOTS.len());
    let after = wire_applies(dir);
    assert_eq!(after.len(), SLOTS.len());
    assert_eq!(after[0], *push);
    assert!(
        after
            .iter()
            .zip(SLOTS)
            .all(|(call, slot)| call["slot"] == slot)
    );
    let remote: Value = serde_json::from_slice(
        &fs::read(dir.join("remote-state.json")).expect("read fake provider state"),
    )
    .expect("decode fake state");
    assert_eq!(
        remote["mutations"],
        json!({"push": 1, "pull_request": 1, "enqueue": 1})
    );
    assert_eq!(remote["apply_calls"], remote["mutations"]);
    let rows = delivery_intents(&fixture.runtime).await;
    let confirmed = rows
        .iter()
        .find(|row| row.key == intent.key)
        .expect("original intent retained");
    let receipt: Value = serde_json::from_str(
        confirmed
            .receipt
            .as_deref()
            .expect("receipt for original intent"),
    )
    .expect("decode original push receipt");
    assert_eq!(effects[0], json!({"slot":"push", "receipt":receipt}));
    assert_eq!(resume(root).await, finished);
    assert_eq!(wire_applies(dir), after);
}

fn next(random: &mut u64) -> u64 {
    *random ^= *random << 13;
    *random ^= *random >> 7;
    *random ^= *random << 17;
    *random
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hundred_seeded_delivery_cli_kills_never_repeat_a_renderer_proposal_effect() {
    let mut random = SEED;
    let draws: Vec<_> = (0..KILLS)
        .map(|_| {
            let slot = (next(&mut random) % SLOTS.len() as u64) as usize;
            let delay = Duration::from_millis(1 + next(&mut random) % 220);
            (slot, delay)
        })
        .collect();
    let start = Instant::now();
    let (confirmed, parked, slots) = tokio::time::timeout(CAMPAIGN_LIMIT, async {
        let mut draws = draws.into_iter().enumerate();
        let mut pending = tokio::task::JoinSet::new();
        let mut confirmed = 0;
        let mut parked = 0;
        let mut slots = [0; SLOTS.len()];
        loop {
            while pending.len() < WIDTH {
                let Some((case, (slot, delay))) = draws.next() else {
                    break;
                };
                pending.spawn(async move {
                    eprintln!(
                        "delivery kill seed={SEED:#x} case={case} slot={} delay={delay:?}",
                        SLOTS[slot]
                    );
                    (slot, trial(slot, delay).await)
                });
            }
            let Some(result) = pending.join_next().await else {
                break;
            };
            let (slot, was_parked) = result.expect("seeded delivery case completed");
            slots[slot] += 1;
            if was_parked {
                parked += 1;
            } else {
                confirmed += 1;
            }
        }
        (confirmed, parked, slots)
    })
    .await
    .expect("seeded delivery crash campaign exceeded four minutes");
    eprintln!(
        "delivery kill seed={SEED:#x} verified_kills={} slots={slots:?} recovered={confirmed} parked={parked} elapsed={:?}",
        confirmed + parked,
        start.elapsed()
    );
    assert_eq!(confirmed + parked, KILLS);
    // Named crash tests require both outcomes independently. In the random
    // trials either outcome is valid, depending on when the provider runs.
    assert!(
        slots.into_iter().all(|cases| cases > 0),
        "all delivery slots must be interrupted"
    );
}
