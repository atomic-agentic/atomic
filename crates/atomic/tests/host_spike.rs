// SPDX-License-Identifier: Apache-2.0

//! The journal host on SQLite: sequence numbers come from the database, an
//! append is checked against the claim epoch in the transaction that writes
//! it, a lapsed lease is reclaimed under a higher epoch, and the old holder's
//! appends are refused, also when they race the reclaim from another
//! connection. The last test drives `atomic __atomic-host-spike` over stdin
//! and stdout.

use atomic_app::host_spike::{Clock, HostError, JournalStore};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

const JOURNAL: &str = "journal";

/// A fresh database path under the test target's scratch directory.
fn database(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "host-spike-{}-{}-{name}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch directory");
    dir.join("journal.db")
}

/// A clock the test moves by hand, shared by every connection it is given to.
fn manual_clock(start: i64) -> (Arc<AtomicI64>, Clock) {
    let now = Arc::new(AtomicI64::new(start));
    let read = Arc::clone(&now);
    (now, Arc::new(move || read.load(Ordering::SeqCst)))
}

fn key(name: &str) -> Value {
    json!([{ "name": JOURNAL }, { "name": "scope", "id": "a/b" }, { "name": name }])
}

fn state(name: &str, value: Value) -> Value {
    json!({ "key": key(name), "kind": "state", "payload": { "value": value } })
}

async fn call(store: &mut JournalStore, method: &str, params: Value) -> Result<Value, HostError> {
    store.call(method, params).await
}

async fn ok(store: &mut JournalStore, method: &str, params: Value) -> Value {
    call(store, method, params)
        .await
        .unwrap_or_else(|error| panic!("{method} failed: {error}"))
}

async fn code(store: &mut JournalStore, method: &str, params: Value) -> &'static str {
    match call(store, method, params).await {
        Ok(result) => panic!("{method} succeeded with {result}"),
        Err(error) => error.code,
    }
}

async fn append(
    store: &mut JournalStore,
    epoch: i64,
    entries: Vec<Value>,
) -> Result<Value, HostError> {
    call(
        store,
        "append",
        json!({ "journal": JOURNAL, "epoch": epoch, "entries": entries }),
    )
    .await
}

async fn claim(store: &mut JournalStore, worker: &str, ttl_ms: i64) -> Value {
    ok(
        store,
        "claim",
        json!({ "journal": JOURNAL, "worker": worker, "ttlMs": ttl_ms }),
    )
    .await
}

fn seqs(fold: &Value) -> Vec<i64> {
    fold["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .map(|entry| entry["seq"].as_i64().expect("seq"))
        .collect()
}

#[tokio::test]
async fn hello_append_and_fold_keep_the_database_order() {
    let path = database("order");
    let (_, clock) = manual_clock(1_000);
    let mut store = JournalStore::open(&path, clock).await.expect("open");
    assert_eq!(
        ok(&mut store, "hello", json!({ "protocol": 1, "worker": "w" })).await,
        json!({ "protocol": 1, "host": "atomic-sqlite" })
    );
    assert_eq!(
        code(&mut store, "hello", json!({ "protocol": 2, "worker": "w" })).await,
        "protocol"
    );
    assert_eq!(
        code(&mut store, "fold", json!({ "journal": JOURNAL })).await,
        "not-found"
    );
    ok(
        &mut store,
        "createBead",
        json!({ "journal": JOURNAL, "effects": {} }),
    )
    .await;
    assert_eq!(
        code(
            &mut store,
            "createBead",
            json!({ "journal": JOURNAL, "effects": {} })
        )
        .await,
        "invalid"
    );
    let held = claim(&mut store, "first", 10_000).await;
    assert_eq!(
        held,
        json!({ "status": "held", "epoch": 1, "leaseUntil": 11_000 })
    );

    let batch = append(
        &mut store,
        1,
        vec![state("a", json!(1)), state("b", json!(2))],
    )
    .await
    .expect("append");
    let tail = append(&mut store, 1, vec![state("c", json!(3))])
        .await
        .expect("append");
    let written: Vec<i64> = batch["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .chain(tail["entries"].as_array().expect("entries"))
        .map(|appended| {
            assert_eq!(appended["existing"], json!(false));
            appended["entry"]["seq"].as_i64().expect("seq")
        })
        .collect();
    assert!(written.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(
        batch["entries"][0]["entry"],
        json!({
            "journal": JOURNAL,
            "seq": written[0],
            "key": key("a"),
            "kind": "state",
            "payload": { "value": 1 },
            "epoch": 1,
        })
    );

    let fold = ok(&mut store, "fold", json!({ "journal": JOURNAL })).await;
    assert_eq!(seqs(&fold), written);
    assert_eq!(fold["head"], json!(written[2]));
    assert_eq!(fold["epoch"], json!(1));
    let after = ok(
        &mut store,
        "fold",
        json!({ "journal": JOURNAL, "after": written[0] }),
    )
    .await;
    assert_eq!(seqs(&after), written[1..].to_vec());

    // A keyed kind answers a repeat with the first entry; a bad entry rolls
    // back its whole batch.
    let read = json!({ "key": key("r"), "kind": "read", "payload": { "value": "first" } });
    let first = append(&mut store, 1, vec![read]).await.expect("read");
    let repeat = json!({ "key": key("r"), "kind": "read", "payload": { "value": "repeat" } });
    let again = append(&mut store, 1, vec![repeat]).await.expect("repeat");
    assert_eq!(again["entries"][0]["existing"], json!(true));
    assert_eq!(again["entries"][0]["entry"], first["entries"][0]["entry"]);
    let foreign = json!({ "key": [{ "name": "other" }], "kind": "state", "payload": null });
    let refused = append(&mut store, 1, vec![state("d", json!(4)), foreign])
        .await
        .expect_err("a foreign key");
    assert_eq!(refused.code, "invalid");
    let host_kind = json!({ "key": key("p"), "kind": "proposal", "payload": {} });
    assert_eq!(
        append(&mut store, 1, vec![host_kind])
            .await
            .expect_err("host kind")
            .code,
        "invalid"
    );
    let fold = ok(&mut store, "fold", json!({ "journal": JOURNAL })).await;
    assert_eq!(seqs(&fold).len(), 4);

    assert_eq!(
        code(&mut store, "propose", json!({ "journal": JOURNAL })).await,
        "unavailable"
    );
}

#[tokio::test]
async fn a_reclaim_raises_the_epoch_and_fences_the_old_holder() {
    let path = database("reclaim");
    let (now, clock) = manual_clock(1_000);
    let mut first = JournalStore::open(&path, Arc::clone(&clock))
        .await
        .expect("open first");
    let mut second = JournalStore::open(&path, clock).await.expect("open second");
    ok(
        &mut first,
        "createBead",
        json!({ "journal": JOURNAL, "effects": {} }),
    )
    .await;

    assert_eq!(
        claim(&mut first, "first", 100).await,
        json!({ "status": "held", "epoch": 1, "leaseUntil": 1_100 })
    );
    assert_eq!(
        claim(&mut second, "second", 100).await,
        json!({ "status": "busy", "holder": "first", "leaseUntil": 1_100 })
    );
    append(&mut first, 1, vec![state("a", json!("first"))])
        .await
        .expect("append under the live claim");

    now.store(1_101, Ordering::SeqCst);
    // A lapsed holder may still renew until someone reclaims.
    assert_eq!(
        ok(
            &mut first,
            "heartbeat",
            json!({ "journal": JOURNAL, "epoch": 1, "ttlMs": 100 })
        )
        .await,
        json!({ "leaseUntil": 1_201 })
    );
    now.store(1_202, Ordering::SeqCst);
    assert_eq!(
        claim(&mut second, "second", 10_000).await,
        json!({ "status": "held", "epoch": 2, "leaseUntil": 11_202 })
    );
    assert_eq!(
        append(&mut first, 1, vec![state("b", json!("stale"))])
            .await
            .expect_err("a stale append")
            .code,
        "stale-epoch"
    );
    assert_eq!(
        code(
            &mut first,
            "heartbeat",
            json!({ "journal": JOURNAL, "epoch": 1, "ttlMs": 100 })
        )
        .await,
        "stale-epoch"
    );
    assert_eq!(
        code(
            &mut first,
            "close",
            json!({ "journal": JOURNAL, "epoch": 1, "status": "failed", "result": null })
        )
        .await,
        "stale-epoch"
    );
    let fold = ok(&mut first, "fold", json!({ "journal": JOURNAL })).await;
    assert_eq!(fold["epoch"], json!(2));
    assert_eq!(seqs(&fold).len(), 1);

    ok(
        &mut second,
        "close",
        json!({ "journal": JOURNAL, "epoch": 2, "status": "done", "result": true }),
    )
    .await;
    assert_eq!(
        claim(&mut first, "third", 100).await,
        json!({ "status": "closed" })
    );
    assert_eq!(
        append(&mut second, 2, vec![state("c", json!("closed"))])
            .await
            .expect_err("closed")
            .code,
        "stale-epoch"
    );
}

/// Two connections race: the old holder makes a few appends under epoch 1
/// while the other reclaims the lapsed lease and appends under epoch 2.
/// Whichever order the database puts them in, no epoch-1 entry lands after
/// the reclaim: every epoch-1 entry comes before the epoch-2 entry, the old
/// holder's accepted appends are exactly the epoch-1 entries, and once it is
/// refused it stays refused.
#[tokio::test]
async fn a_stale_append_racing_a_reclaim_never_lands_after_it() {
    let mut refused_rounds = 0;
    for round in 0..40 {
        let path = database(&format!("race-{round}"));
        let (now, clock) = manual_clock(1_000);
        let mut stale = JournalStore::open(&path, Arc::clone(&clock))
            .await
            .expect("open stale");
        let mut fresh = JournalStore::open(&path, clock).await.expect("open fresh");
        ok(
            &mut stale,
            "createBead",
            json!({ "journal": JOURNAL, "effects": {} }),
        )
        .await;
        assert_eq!(claim(&mut stale, "stale", 100).await["epoch"], json!(1));
        now.store(1_101, Ordering::SeqCst);

        let old_holder = async {
            let mut accepted = 0usize;
            let mut refused = false;
            for n in 0..(round % 4) + 1 {
                match append(&mut stale, 1, vec![state("s", json!(n))]).await {
                    Ok(_) if !refused => accepted += 1,
                    Ok(result) => panic!("round {round}: accepted after a refusal: {result}"),
                    Err(error) => {
                        assert_eq!(error.code, "stale-epoch", "{error}");
                        refused = true;
                    }
                }
            }
            (accepted, refused)
        };
        let new_holder = async {
            let held = claim(&mut fresh, "fresh", 10_000).await;
            assert_eq!(held["epoch"], json!(2), "round {round}");
            append(&mut fresh, 2, vec![state("f", json!("fresh"))])
                .await
                .expect("append under the new claim");
        };
        let ((accepted, refused), ()) = tokio::join!(old_holder, new_holder);
        if refused {
            refused_rounds += 1;
        }
        assert_eq!(
            append(&mut stale, 1, vec![state("late", json!(true))])
                .await
                .expect_err("an append after the reclaim")
                .code,
            "stale-epoch"
        );

        let fold = ok(&mut stale, "fold", json!({ "journal": JOURNAL })).await;
        let epochs: Vec<i64> = fold["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .map(|entry| entry["epoch"].as_i64().expect("epoch"))
            .collect();
        assert!(
            epochs.windows(2).all(|pair| pair[0] <= pair[1]),
            "round {round}: epochs out of order: {epochs:?}"
        );
        assert_eq!(epochs.iter().filter(|epoch| **epoch == 1).count(), accepted);
        assert_eq!(epochs.iter().filter(|epoch| **epoch == 2).count(), 1);
        assert_eq!(fold["epoch"], json!(2));
    }
    eprintln!("the old holder was refused inside the race in {refused_rounds} of 40 rounds");
}

/// Two connections race to reclaim one lapsed lease: one holds it under the
/// next epoch and the other finds it busy.
#[tokio::test]
async fn two_reclaims_race_and_one_wins() {
    for round in 0..20 {
        let path = database(&format!("claims-{round}"));
        let (now, clock) = manual_clock(1_000);
        let mut a = JournalStore::open(&path, Arc::clone(&clock))
            .await
            .expect("open a");
        let mut b = JournalStore::open(&path, clock).await.expect("open b");
        ok(
            &mut a,
            "createBead",
            json!({ "journal": JOURNAL, "effects": {} }),
        )
        .await;
        claim(&mut a, "first", 100).await;
        now.store(1_101, Ordering::SeqCst);
        let (x, y) = tokio::join!(claim(&mut a, "a", 1_000), claim(&mut b, "b", 1_000));
        let mut statuses = [x["status"].clone(), y["status"].clone()];
        statuses.sort_by_key(|status| status.to_string());
        assert_eq!(statuses, [json!("busy"), json!("held")], "round {round}");
        let winner = if x["status"] == "held" { &x } else { &y };
        assert_eq!(winner["epoch"], json!(2));
    }
}

#[test]
fn the_binary_serves_the_journal_over_stdio() {
    let path = database("stdio");
    let mut child = Command::new(env!("CARGO_BIN_EXE_atomic"))
        .arg("__atomic-host-spike")
        .arg("--db")
        .arg(&path)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the host");
    let calls = [
        json!({ "id": 1, "method": "hello", "params": { "protocol": 1, "worker": "w" } }),
        json!({ "id": 2, "method": "createBead", "params": { "journal": JOURNAL, "effects": {} } }),
        json!({ "id": 3, "method": "claim", "params": { "journal": JOURNAL, "worker": "w", "ttlMs": 60_000 } }),
        json!({ "id": 4, "method": "append", "params": { "journal": JOURNAL, "epoch": 1, "entries": [state("a", json!(1))] } }),
        json!({ "id": 5, "method": "fold", "params": { "journal": JOURNAL, "after": 0 } }),
        json!({ "id": 6, "method": "append", "params": { "journal": JOURNAL, "epoch": 7, "entries": [state("a", json!(2))] } }),
        json!({ "id": 7, "method": "setTimer", "params": { "journal": JOURNAL } }),
    ];
    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
    let mut replies = Vec::new();
    // One call at a time, so each reply follows the call it answers.
    for call in &calls {
        writeln!(stdin, "{call}").expect("write a call");
        stdin.flush().expect("flush");
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read a reply");
        replies.push(serde_json::from_str::<Value>(&line).expect("a JSON reply"));
    }
    drop(stdin);
    let output = child.wait_with_output().expect("host exit");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "host failed: {stderr}");

    assert_eq!(
        replies[0],
        json!({ "id": 1, "result": { "protocol": 1, "host": "atomic-sqlite" } })
    );
    assert_eq!(replies[1], json!({ "id": 2, "result": null }));
    assert_eq!(replies[2]["result"]["status"], json!("held"));
    assert_eq!(replies[2]["result"]["epoch"], json!(1));
    let seq = replies[3]["result"]["entries"][0]["entry"]["seq"].clone();
    assert!(seq.as_i64().is_some_and(|seq| seq >= 1));
    assert_eq!(replies[4]["result"]["entries"][0]["seq"], seq);
    assert_eq!(replies[4]["result"]["head"], seq);
    assert_eq!(replies[5]["error"]["code"], json!("stale-epoch"));
    assert_eq!(replies[6]["error"]["code"], json!("unavailable"));
}
