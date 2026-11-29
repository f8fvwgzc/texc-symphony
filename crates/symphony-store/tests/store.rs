//! Integration tests for the public `Store` API.
//!
//! Tests that use [`memory`] run against SQLite by default and against PostgreSQL when
//! `SYMPHONY_TEST_POSTGRES_URL` is set (each test gets its own schema), so every operation is
//! checked on both databases. File-specific tests always use SQLite.

use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use serde_json::json;
use symphony_store::{
    INTERRUPTED_ERROR, INTERRUPTED_EVENT_KIND, NewRun, RetryRecord, RunId, RunQuery, RunStatus,
    SCHEMA_VERSION, Store, StoreError, TokenUsage,
};

fn memory() -> Store {
    match std::env::var("SYMPHONY_TEST_POSTGRES_URL") {
        Ok(url) if !url.trim().is_empty() => postgres_store(&url),
        _ => Store::open_in_memory().expect("in-memory store"),
    }
}

/// A store in a fresh schema of the test database.
fn postgres_store(url: &str) -> Store {
    postgres_store_named(url).0
}

/// [`postgres_store`] and its schema, which is also its connections' `application_name`.
fn postgres_store_named(url: &str) -> (Store, String) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let schema = format!(
        "symphony_test_{}_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        Utc::now().timestamp_micros()
    );
    let admin = url.to_owned();
    let create = schema.clone();
    // The synchronous client runs its own runtime: keep it off the test's runtime thread.
    std::thread::spawn(move || {
        let mut client = postgres::Client::connect(&admin, postgres::NoTls).unwrap();
        client
            .batch_execute(&format!("CREATE SCHEMA {create}"))
            .unwrap();
    })
    .join()
    .unwrap();
    let separator = if url.contains('?') { '&' } else { '?' };
    let store = Store::open_postgres(&format!(
        "{url}{separator}options=-csearch_path%3D{schema}&application_name={schema}"
    ))
    .expect("postgres store");
    (store, schema)
}

#[tokio::test]
async fn a_lost_postgres_connection_is_reopened() {
    let Some(url) = std::env::var("SYMPHONY_TEST_POSTGRES_URL")
        .ok()
        .filter(|u| !u.trim().is_empty())
    else {
        return;
    };
    let (store, schema) = postgres_store_named(&url);
    store.start_run(new_run("MT-1")).await.unwrap();
    // The database drops the connection (a restart, a failover, an idle timeout on the path).
    std::thread::spawn(move || {
        let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
        let ended = admin
            .query(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = $1",
                &[&schema],
            )
            .unwrap();
        assert_eq!(ended.len(), 1, "the store's one connection");
    })
    .join()
    .unwrap();
    // The first operation may meet the dead connection and fail, or the driver may notice the
    // close first and the store reconnect before it runs. Only the former marks it degraded.
    if let Err(err) = store.list_runs(RunQuery::default()).await {
        assert!(store.is_degraded(), "a failed op marks the store degraded");
        assert!(
            matches!(err, StoreError::ConnectionLost(_)) && err.is_transient(),
            "the op that met the dead connection says so: {err}"
        );
    }
    // Either way the store recovers and serves the same schema, no longer degraded.
    let page = store.list_runs(RunQuery::default()).await.unwrap();
    assert_eq!(page.runs.len(), 1, "the same schema after reconnecting");
    assert!(!store.is_degraded(), "healthy again after reconnecting");
}

fn new_run(issue: &str) -> NewRun {
    NewRun {
        issue_title: Some(format!("Title of {issue}")),
        ..NewRun::new(format!("id-{issue}"), issue)
    }
}

#[tokio::test]
async fn migrations_are_idempotent_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/dir/symphony.db");

    let store = Store::open(&path).unwrap();
    assert_eq!(store.path(), Some(path.as_path()));
    let id = store.start_run(new_run("MT-1")).await.unwrap();
    drop(store);

    for _ in 0..3 {
        let store = Store::open(&path).unwrap();
        assert!(store.get_run(id).await.unwrap().is_some());
        drop(store);
    }

    let raw = rusqlite::Connection::open(&path).unwrap();
    let version: u32 = raw
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA_VERSION);
    let mode: String = raw
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .unwrap();
    assert_eq!(mode.to_lowercase(), "wal");
}

#[tokio::test]
async fn refuses_database_from_newer_build() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("future.db");
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch(&format!("PRAGMA user_version = {}", SCHEMA_VERSION + 5))
        .unwrap();
    drop(raw);
    let err = Store::open(&path).unwrap_err();
    assert!(matches!(err, StoreError::SchemaTooNew { .. }), "{err}");
}

#[test]
fn open_failure_is_an_error_not_a_panic() {
    let dir = tempfile::tempdir().unwrap();
    // A directory cannot be opened as a database file.
    let err = Store::open(dir.path()).unwrap_err();
    assert!(err.to_string().starts_with("store_"), "{err}");
}

#[tokio::test]
async fn run_crud_round_trip() {
    let store = memory();
    let started = Utc::now() - ChronoDuration::seconds(90);
    let id = store
        .start_run(NewRun {
            attempt: 2,
            worker_host: Some("dm-dev2".into()),
            started_at: Some(started),
            ..new_run("MT-7")
        })
        .await
        .unwrap();

    let run = store.get_run(id).await.unwrap().unwrap();
    assert_eq!(run.id, id);
    assert_eq!(run.issue_id, "id-MT-7");
    assert_eq!(run.issue_identifier, "MT-7");
    assert_eq!(run.issue_title.as_deref(), Some("Title of MT-7"));
    assert_eq!(run.attempt, 2);
    assert_eq!(run.status, RunStatus::Running);
    assert_eq!(
        run.started_at.timestamp_millis(),
        started.timestamp_millis()
    );
    assert_eq!(run.finished_at, None);
    assert_eq!(run.tokens, TokenUsage::default());

    store
        .update_runtime_info(id, None, Some("/workspaces/MT-7".into()))
        .await
        .unwrap();
    store
        .update_tokens(
            id,
            TokenUsage {
                input: 4,
                cached: 3,
                output: 8,
                total: 12,
            },
        )
        .await
        .unwrap();
    assert_eq!(store.increment_turns(id).await.unwrap(), 1);
    assert_eq!(store.increment_turns(id).await.unwrap(), 2);

    let finished = store
        .finish_run(id, RunStatus::Failed, Some("boom".into()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(finished.status, RunStatus::Failed);
    assert_eq!(finished.error.as_deref(), Some("boom"));
    assert_eq!(finished.turns, 2);
    assert_eq!(finished.worker_host.as_deref(), Some("dm-dev2"));
    assert_eq!(finished.workspace_path.as_deref(), Some("/workspaces/MT-7"));
    assert_eq!(finished.tokens.total, 12);
    assert_eq!(finished.tokens.cached, 3);
    let duration = finished.duration_ms.unwrap();
    assert!((90_000..120_000).contains(&duration), "{duration}");
    assert_eq!(store.get_run(id).await.unwrap(), Some(finished));

    // Finishing twice, finishing as running, and unknown ids are errors.
    assert_eq!(
        store.finish_run(id, RunStatus::Succeeded, None).await,
        Err(StoreError::RunAlreadyFinished(id))
    );
    assert!(matches!(
        store.finish_run(id, RunStatus::Running, None).await,
        Err(StoreError::InvalidArgument(_))
    ));
    let missing = RunId(9_999);
    assert_eq!(store.get_run(missing).await, Ok(None));
    assert_eq!(
        store.finish_run(missing, RunStatus::Failed, None).await,
        Err(StoreError::RunNotFound(missing))
    );
    assert_eq!(
        store.update_tokens(missing, TokenUsage::default()).await,
        Err(StoreError::RunNotFound(missing))
    );
    assert_eq!(
        store.increment_turns(missing).await,
        Err(StoreError::RunNotFound(missing))
    );
    assert_eq!(
        store.append_event(missing, "x", None, None).await,
        Err(StoreError::RunNotFound(missing))
    );
    assert!(matches!(
        store.start_run(NewRun::new("", "MT-x")).await,
        Err(StoreError::InvalidArgument(_))
    ));
}

#[tokio::test]
async fn identifier_falls_back_to_issue_id() {
    let store = memory();
    let id = store.start_run(NewRun::new("issue-9", "")).await.unwrap();
    let run = store.get_run(id).await.unwrap().unwrap();
    assert_eq!(run.issue_identifier, "issue-9");
}

#[tokio::test]
async fn events_have_per_run_sequences() {
    let store = memory();
    let a = store.start_run(new_run("MT-A")).await.unwrap();
    let b = store.start_run(new_run("MT-B")).await.unwrap();

    assert_eq!(
        store
            .append_event(a, "session_started", Some("hello".into()), None)
            .await,
        Ok(1)
    );
    assert_eq!(
        store.append_event(b, "session_started", None, None).await,
        Ok(1)
    );
    let payload = json!({"method": "turn/completed", "params": {"usage": {"input_tokens": 3}}});
    assert_eq!(
        store
            .append_event(a, "turn_completed", None, Some(payload.clone()))
            .await,
        Ok(2)
    );
    assert_eq!(
        store.append_event(a, "notification", None, None).await,
        Ok(3)
    );
    assert!(matches!(
        store.append_event(a, " ", None, None).await,
        Err(StoreError::InvalidArgument(_))
    ));

    let events = store.list_events(a, None, None).await.unwrap();
    let seqs: Vec<i64> = events.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, vec![1, 2, 3]);
    assert_eq!(events[0].kind, "session_started");
    assert_eq!(events[0].message.as_deref(), Some("hello"));
    assert_eq!(events[1].payload, Some(payload));
    assert!(events.windows(2).all(|w| w[0].at <= w[1].at));

    let tail = store.list_events(a, Some(1), Some(1)).await.unwrap();
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].seq, 2);
    assert!(
        store
            .list_events(a, Some(3), None)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(store.list_events(b, None, None).await.unwrap().len(), 1);

    let json = serde_json::to_value(&events[0]).unwrap();
    assert_eq!(json["run_id"], a.0);
    assert_eq!(json["seq"], 1);
    assert_eq!(json["kind"], "session_started");
    assert!(json["at"].as_str().unwrap().ends_with('Z'));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_appends_get_unique_gap_free_seqs() {
    let store = memory();
    let runs = [
        store.start_run(new_run("MT-C1")).await.unwrap(),
        store.start_run(new_run("MT-C2")).await.unwrap(),
    ];
    const TASKS: usize = 32;
    const PER_TASK: usize = 25;

    let mut handles = Vec::new();
    for task in 0..TASKS {
        let store = store.clone();
        let run = runs[task % 2];
        handles.push(tokio::spawn(async move {
            let mut seqs = Vec::new();
            for i in 0..PER_TASK {
                let seq = store
                    .append_event(run, "notification", Some(format!("{task}-{i}")), None)
                    .await
                    .unwrap();
                seqs.push(seq);
            }
            // Within one submitter, seqs follow submission order.
            assert!(seqs.windows(2).all(|w| w[0] < w[1]));
            seqs
        }));
    }
    // Fire-and-forget writes from another clone interleave safely.
    for _ in 0..10 {
        store.increment_turns(runs[0]).detach();
    }
    for handle in handles {
        handle.await.unwrap();
    }
    store.flush().await.unwrap();

    let expected_per_run = (TASKS / 2 * PER_TASK) as i64;
    for run in runs {
        let events = store.list_events(run, None, Some(1000)).await.unwrap();
        let seqs: Vec<i64> = events.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, (1..=expected_per_run).collect::<Vec<_>>());
    }
    assert_eq!(store.get_run(runs[0]).await.unwrap().unwrap().turns, 10);
}

#[tokio::test]
async fn list_runs_paginates_with_before_id_cursor() {
    let store = memory();
    let mut ids = Vec::new();
    for i in 0..7 {
        ids.push(store.start_run(new_run(&format!("MT-{i}"))).await.unwrap());
    }

    let page1 = store
        .list_runs(RunQuery {
            limit: Some(3),
            ..RunQuery::default()
        })
        .await
        .unwrap();
    let got: Vec<RunId> = page1.runs.iter().map(|r| r.id).collect();
    assert_eq!(got, vec![ids[6], ids[5], ids[4]]);
    assert_eq!(page1.next_before_id, Some(ids[4].0));

    let page2 = store
        .list_runs(RunQuery {
            limit: Some(3),
            before_id: page1.next_before_id,
            ..RunQuery::default()
        })
        .await
        .unwrap();
    let got: Vec<RunId> = page2.runs.iter().map(|r| r.id).collect();
    assert_eq!(got, vec![ids[3], ids[2], ids[1]]);
    assert_eq!(page2.next_before_id, Some(ids[1].0));

    let page3 = store
        .list_runs(RunQuery {
            limit: Some(3),
            before_id: page2.next_before_id,
            ..RunQuery::default()
        })
        .await
        .unwrap();
    let got: Vec<RunId> = page3.runs.iter().map(|r| r.id).collect();
    assert_eq!(got, vec![ids[0]]);
    assert_eq!(page3.next_before_id, None);

    // Exactly-full last page reports no further cursor.
    let exact = store
        .list_runs(RunQuery {
            limit: Some(7),
            ..RunQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(exact.runs.len(), 7);
    assert_eq!(exact.next_before_id, None);

    // Default and maximum limits.
    let all = store.list_runs(RunQuery::default()).await.unwrap();
    assert_eq!(all.runs.len(), 7);
}

#[tokio::test]
async fn list_runs_respects_default_and_max_limit() {
    let store = memory();
    for i in 0..230 {
        store.start_run(new_run(&format!("MT-{i}"))).detach();
    }
    store.flush().await.unwrap();
    let default_page = store.list_runs(RunQuery::default()).await.unwrap();
    assert_eq!(default_page.runs.len(), 50);
    assert!(default_page.next_before_id.is_some());
    let capped = store
        .list_runs(RunQuery {
            limit: Some(10_000),
            ..RunQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(capped.runs.len(), 200);
}

#[tokio::test]
async fn list_runs_filters_by_identifier_and_status() {
    let store = memory();
    let a1 = store.start_run(new_run("MT-A")).await.unwrap();
    let b1 = store.start_run(new_run("MT-B")).await.unwrap();
    let a2 = store
        .start_run(NewRun {
            attempt: 1,
            ..new_run("MT-A")
        })
        .await
        .unwrap();
    store
        .finish_run(a1, RunStatus::Failed, Some("x".into()))
        .await
        .unwrap();
    store
        .finish_run(b1, RunStatus::Succeeded, None)
        .await
        .unwrap();

    let only_a = store
        .list_runs(RunQuery {
            issue_identifier: Some("MT-A".into()),
            ..RunQuery::default()
        })
        .await
        .unwrap();
    let got: Vec<RunId> = only_a.runs.iter().map(|r| r.id).collect();
    assert_eq!(got, vec![a2, a1]);

    let failed = store
        .list_runs(RunQuery {
            status: Some(RunStatus::Failed),
            ..RunQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(failed.runs.len(), 1);
    assert_eq!(failed.runs[0].id, a1);

    let running_a = store
        .list_runs(RunQuery {
            issue_identifier: Some("MT-A".into()),
            status: Some(RunStatus::Running),
            ..RunQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(running_a.runs.len(), 1);
    assert_eq!(running_a.runs[0].id, a2);

    let none = store
        .list_runs(RunQuery {
            issue_identifier: Some("MT-Z".into()),
            ..RunQuery::default()
        })
        .await
        .unwrap();
    assert!(none.runs.is_empty());
    assert_eq!(none.next_before_id, None);

    // Query-string style deserialization (what the HTTP layer will use).
    let query: RunQuery =
        serde_json::from_value(json!({"issue_identifier": "MT-A", "status": "running"})).unwrap();
    assert_eq!(store.list_runs(query).await.unwrap().runs.len(), 1);
}

#[tokio::test]
async fn totals_aggregate_all_runs() {
    let store = memory();
    let empty = store.totals().await.unwrap();
    assert_eq!(empty.runs_total, 0);
    assert_eq!(empty.runtime_ms, 0);

    let past = Utc::now() - ChronoDuration::seconds(10);
    let ok = store
        .start_run(NewRun {
            started_at: Some(past),
            ..new_run("MT-1")
        })
        .await
        .unwrap();
    let bad = store
        .start_run(NewRun {
            started_at: Some(past),
            ..new_run("MT-2")
        })
        .await
        .unwrap();
    let live = store.start_run(new_run("MT-3")).await.unwrap();
    for (run, n) in [(ok, 1), (bad, 10), (live, 100)] {
        store
            .update_tokens(
                run,
                TokenUsage {
                    input: n,
                    cached: 4 * n,
                    output: 2 * n,
                    total: 3 * n,
                },
            )
            .await
            .unwrap();
    }
    store
        .finish_run(ok, RunStatus::Succeeded, None)
        .await
        .unwrap();
    store
        .finish_run(bad, RunStatus::Failed, Some("e".into()))
        .await
        .unwrap();

    let totals = store.totals().await.unwrap();
    assert_eq!(totals.runs_total, 3);
    assert_eq!(totals.runs_succeeded, 1);
    assert_eq!(totals.runs_failed, 1);
    assert_eq!(
        totals.tokens,
        TokenUsage {
            input: 111,
            cached: 444,
            output: 222,
            total: 333
        }
    );
    assert!(totals.runtime_ms >= 20_000, "{}", totals.runtime_ms);

    let json = serde_json::to_value(totals).unwrap();
    for key in [
        "runs_total",
        "runs_succeeded",
        "runs_failed",
        "tokens",
        "runtime_ms",
    ] {
        assert!(json.get(key).is_some(), "missing {key}");
    }
}

#[tokio::test]
async fn interrupted_runs_are_recovered_on_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("symphony.db");

    let (running, done) = {
        let store = Store::open(&path).unwrap();
        let running = store.start_run(new_run("MT-R")).await.unwrap();
        store
            .append_event(running, "session_started", None, None)
            .await
            .unwrap();
        let done = store.start_run(new_run("MT-D")).await.unwrap();
        store
            .finish_run(done, RunStatus::Succeeded, None)
            .await
            .unwrap();
        store.flush().await.unwrap();
        (running, done)
        // Store dropped here without finishing `running`: simulates a crash.
    };

    let store = Store::open(&path).unwrap();
    assert_eq!(store.mark_interrupted_runs().await, Ok(1));
    assert_eq!(store.mark_interrupted_runs().await, Ok(0));

    let run = store.get_run(running).await.unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Cancelled);
    assert_eq!(run.error.as_deref(), Some(INTERRUPTED_ERROR));
    assert_eq!(run.error.as_deref(), Some("interrupted by restart"));
    assert!(run.finished_at.is_some());
    assert!(run.duration_ms.unwrap() >= 0);

    let events = store.list_events(running, None, None).await.unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].seq, 2);
    assert_eq!(events[1].kind, INTERRUPTED_EVENT_KIND);

    let untouched = store.get_run(done).await.unwrap().unwrap();
    assert_eq!(untouched.status, RunStatus::Succeeded);
    assert_eq!(untouched.error, None);
}

#[tokio::test]
async fn prune_deletes_old_finished_runs_and_their_events() {
    let store = memory();
    let old = Utc::now() - ChronoDuration::days(40);
    let mut old_ids = Vec::new();
    for i in 0..3 {
        let id = store
            .start_run(NewRun {
                started_at: Some(old),
                ..new_run(&format!("MT-OLD-{i}"))
            })
            .await
            .unwrap();
        store.append_event(id, "a", None, None).await.unwrap();
        store.append_event(id, "b", None, None).await.unwrap();
        old_ids.push(id);
    }
    // Finish the first two; the third is still running and must survive.
    store
        .finish_run(old_ids[0], RunStatus::Succeeded, None)
        .await
        .unwrap();
    store
        .finish_run(old_ids[1], RunStatus::Failed, None)
        .await
        .unwrap();
    let recent = store.start_run(new_run("MT-NEW")).await.unwrap();
    store
        .finish_run(recent, RunStatus::Succeeded, None)
        .await
        .unwrap();

    let thirty_days = Duration::from_secs(30 * 86_400);

    // keep_min_runs protects the newest runs regardless of age.
    let stats = store.prune(thirty_days, 3).await.unwrap();
    assert_eq!(stats.runs_deleted, 1);
    assert_eq!(stats.events_deleted, 2);
    assert_eq!(store.get_run(old_ids[0]).await.unwrap(), None);
    assert!(
        store
            .list_events(old_ids[0], None, None)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(store.get_run(old_ids[1]).await.unwrap().is_some());

    let stats = store.prune(thirty_days, 0).await.unwrap();
    assert_eq!(stats.runs_deleted, 1);
    assert_eq!(stats.events_deleted, 2);
    assert_eq!(store.get_run(old_ids[1]).await.unwrap(), None);

    // Running runs and recent runs are never pruned.
    assert!(store.get_run(old_ids[2]).await.unwrap().is_some());
    assert!(store.get_run(recent).await.unwrap().is_some());
    assert_eq!(store.prune(thirty_days, 0).await.unwrap().runs_deleted, 0);
    assert_eq!(store.totals().await.unwrap().runs_total, 2);

    // A zero window prunes every finished run beyond keep_min_runs.
    tokio::time::sleep(Duration::from_millis(5)).await;
    let stats = store.prune(Duration::ZERO, 0).await.unwrap();
    assert_eq!(stats.runs_deleted, 1);
    assert!(store.get_run(old_ids[2]).await.unwrap().is_some());
}

fn retry(issue_id: &str, attempt: u32, due_in_ms: i64) -> RetryRecord {
    // Millisecond precision, as stored.
    let due_at = chrono::DateTime::from_timestamp_millis(
        (Utc::now() + ChronoDuration::milliseconds(due_in_ms)).timestamp_millis(),
    )
    .unwrap();
    RetryRecord {
        issue_id: issue_id.into(),
        attempt,
        read_failures: 0,
        due_at,
        identifier: format!("MT-{issue_id}"),
        issue_url: Some(format!("https://example.org/{issue_id}")),
        error: Some("agent exited: boom".into()),
        worker_host: None,
        workspace_path: Some(format!("/tmp/ws/MT-{issue_id}")),
        continuations: 0,
    }
}

#[tokio::test]
async fn the_retry_queue_survives_a_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("symphony.db");
    let late = RetryRecord {
        read_failures: 4,
        continuations: 2,
        ..retry("a", 3, 60_000)
    };
    let soon = retry("b", 1, 1_000);
    {
        let store = Store::open(&path).unwrap();
        store
            .save_retry(RetryRecord {
                read_failures: 9,
                ..retry("a", 2, 30_000)
            })
            .detach();
        // One retry per issue: the newer one replaces the older, failed reads included.
        store.save_retry(late.clone()).detach();
        store
            .save_retry(RetryRecord {
                read_failures: 9,
                ..soon.clone()
            })
            .detach();
        store.save_retry(soon.clone()).detach();
        store.save_retry(retry("gone", 1, 0)).detach();
        store.delete_retry("gone").detach();
        store.delete_retry("never-queued").await.unwrap();
        store.flush().await.unwrap();
    }
    let store = Store::open(&path).unwrap();
    assert_eq!(store.list_retries().await.unwrap(), vec![soon, late]);

    let disabled = Store::disabled();
    disabled.save_retry(retry("a", 1, 0)).await.unwrap();
    assert!(disabled.list_retries().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_retry_carries_its_continuation_count() {
    let store = memory();
    let continued = |issue_id, continuations| RetryRecord {
        continuations,
        ..retry(issue_id, 1, 1_000)
    };
    store.save_retry(continued("a", 4)).detach();
    store.save_retry(continued("b", 4)).detach();
    // A replacement replaces the count too, down to none.
    store.save_retry(continued("a", 0)).detach();
    store.save_retry(continued("b", 5)).detach();
    // The count goes with its retry.
    store.save_retry(continued("gone", 1)).detach();
    store.delete_retry("gone").await.unwrap();
    let counts: Vec<_> = store
        .list_retries()
        .await
        .unwrap()
        .into_iter()
        .map(|retry| (retry.issue_id, retry.continuations))
        .collect();
    assert_eq!(counts, [("a".to_owned(), 0), ("b".to_owned(), 5)]);
}

#[tokio::test]
async fn disabled_store_is_a_silent_no_op() {
    let store = Store::disabled();
    assert!(!store.is_enabled());
    assert_eq!(store.path(), None);
    assert_eq!(format!("{store:?}"), "Store(disabled)");

    let id = store.start_run(new_run("MT-1")).await.unwrap();
    assert_eq!(id, RunId::DISABLED);
    assert_eq!(store.append_event(id, "x", None, None).await, Ok(0));
    assert_eq!(store.update_tokens(id, TokenUsage::default()).await, Ok(()));
    assert_eq!(store.increment_turns(id).await, Ok(0));
    assert_eq!(store.update_runtime_info(id, None, None).await, Ok(()));
    assert_eq!(
        store.finish_run(id, RunStatus::Failed, None).await,
        Ok(None)
    );
    assert_eq!(store.get_run(id).await, Ok(None));
    assert!(
        store
            .list_runs(RunQuery::default())
            .await
            .unwrap()
            .runs
            .is_empty()
    );
    assert!(store.list_events(id, None, None).await.unwrap().is_empty());
    assert_eq!(store.totals().await.unwrap().runs_total, 0);
    assert_eq!(store.mark_interrupted_runs().await, Ok(0));
    assert_eq!(
        store.prune(Duration::ZERO, 0).await.unwrap().runs_deleted,
        0
    );
    store.flush().await.unwrap();
}

#[tokio::test]
async fn fire_and_forget_writes_land_and_failures_do_not_panic() {
    let store = memory();
    let id = store.start_run(new_run("MT-F")).await.unwrap();
    store.append_event(id, "one", None, None).detach();
    store
        .append_event(RunId(424_242), "orphan", None, None)
        .detach();
    drop(store.update_tokens(
        id,
        TokenUsage {
            input: 1,
            cached: 0,
            output: 2,
            total: 3,
        },
    ));
    store.flush().await.unwrap();
    assert_eq!(store.list_events(id, None, None).await.unwrap().len(), 1);
    assert_eq!(store.get_run(id).await.unwrap().unwrap().tokens.total, 3);
}

#[tokio::test]
async fn clones_share_one_database() {
    let store = memory();
    let other = store.clone();
    let id = store.start_run(new_run("MT-S")).await.unwrap();
    drop(store);
    assert!(other.get_run(id).await.unwrap().is_some());
}

#[tokio::test]
async fn usage_is_summed_per_issue_and_since_a_time_with_cost() {
    let store = memory();
    let now = Utc::now();
    let old = store
        .start_run(NewRun {
            started_at: Some(now - ChronoDuration::days(2)),
            ..new_run("MT-1")
        })
        .await
        .unwrap();
    let today = store.start_run(new_run("MT-1")).await.unwrap();
    let other = store.start_run(new_run("MT-2")).await.unwrap();
    let tokens = |n: u64| TokenUsage {
        input: n,
        cached: 0,
        output: n,
        total: 2 * n,
    };
    store.update_usage(old, tokens(100), 1_000).await.unwrap();
    store.update_usage(today, tokens(10), 50).await.unwrap();
    store.update_usage(other, tokens(1), 5).await.unwrap();

    let issue = store.issue_usage("id-MT-1").await.unwrap();
    assert_eq!(issue.tokens.total, 220);
    assert_eq!(issue.cost_micro_usd, 1_050);
    let day = store
        .usage_since(now - ChronoDuration::hours(1))
        .await
        .unwrap();
    assert_eq!(day.tokens.total, 22);
    assert_eq!(day.cost_micro_usd, 55);
    let run = store.get_run(today).await.unwrap().unwrap();
    assert_eq!(run.cost_micro_usd, 50);
    assert_eq!(store.totals().await.unwrap().cost_micro_usd, 1_055);
    assert!(matches!(
        store.update_usage(RunId(999), tokens(1), 1).await,
        Err(StoreError::RunNotFound(_))
    ));
}

#[tokio::test]
async fn control_values_survive_a_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("symphony.db");
    let store = Store::open(&path).unwrap();
    assert_eq!(store.control("paused").await.unwrap(), None);
    store
        .set_control("paused", Some("operator".into()))
        .await
        .unwrap();
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(
        store.control("paused").await.unwrap().as_deref(),
        Some("operator")
    );
    store.set_control("paused", None).await.unwrap();
    assert_eq!(store.control("paused").await.unwrap(), None);
    assert_eq!(Store::disabled().control("paused").await.unwrap(), None);
}

#[tokio::test]
async fn payload_retention_clears_old_payloads_but_keeps_events() {
    let store = memory();
    let run = store.start_run(new_run("MT-1")).await.unwrap();
    store
        .append_event(
            run,
            "notification",
            Some("cmd".into()),
            Some(json!({"out": "x"})),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .prune_payloads(Duration::from_secs(3600))
            .await
            .unwrap(),
        0
    );
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(store.prune_payloads(Duration::ZERO).await.unwrap(), 1);
    let events = store.list_events(run, None, None).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].payload, None);
    assert_eq!(events[0].message.as_deref(), Some("cmd"));
}

#[test]
fn a_full_queue_refuses_work_instead_of_growing() {
    // No runtime is driving replies here; the database thread drains the queue as fast as it
    // can, so flood it from many threads and expect either success or `Busy`, never a panic.
    let store = memory();
    let mut busy = 0;
    let pending: Vec<_> = (0..symphony_store::STORE_QUEUE_CAPACITY * 3)
        .map(|_| store.flush())
        .collect();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    for op in pending {
        match runtime.block_on(op) {
            Ok(()) => {}
            Err(StoreError::Busy) => busy += 1,
            Err(other) => panic!("unexpected {other}"),
        }
    }
    assert!(busy <= symphony_store::STORE_QUEUE_CAPACITY * 2, "{busy}");
}

fn task(prompt: &str) -> symphony_store::NewTask {
    symphony_store::NewTask {
        title: Some("t".into()),
        prompt: prompt.into(),
        metadata: Some(json!({"ticket": 7})),
        limits: symphony_store::TaskLimits {
            max_tokens: Some(1000),
            timeout_ms: None,
        },
        ..Default::default()
    }
}

#[tokio::test]
async fn tasks_move_through_their_lifecycle() {
    use symphony_store::{TaskQuery, TaskStatus};
    let store = memory();
    let created = store.create_task(task("Summarize README")).await.unwrap();
    assert_eq!(created.status, TaskStatus::Queued);
    assert_eq!(created.identifier, format!("task-{}", created.id));
    assert_eq!(created.metadata, Some(json!({"ticket": 7})));
    assert_eq!(created.limits.max_tokens, Some(1000));

    let queued = store.queued_tasks(10).await.unwrap();
    assert_eq!(queued.len(), 1);
    let running = store.start_task(created.id).await.unwrap().unwrap();
    assert_eq!((running.status, running.attempts), (TaskStatus::Running, 1));
    assert!(running.started_at.is_some());
    assert_eq!(
        store.start_task(created.id).await.unwrap(),
        None,
        "claimed once"
    );
    assert!(store.queued_tasks(10).await.unwrap().is_empty());

    let blocked = store
        .finish_task(
            created.id,
            TaskStatus::Blocked,
            None,
            Some("needs input".into()),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(blocked.status, TaskStatus::Blocked);
    assert_eq!(blocked.finished_at, None);
    let requeued = store
        .requeue_task(created.id, Some("Use the main branch.".into()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(requeued.status, TaskStatus::Queued);
    assert!(
        requeued
            .prompt
            .ends_with("Operator reply:\nUse the main branch.")
    );
    assert_eq!(requeued.error, None);

    store.start_task(created.id).await.unwrap().unwrap();
    let done = store
        .finish_task(
            created.id,
            TaskStatus::Succeeded,
            Some("All good".into()),
            None,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.status, TaskStatus::Succeeded);
    assert_eq!(done.result.as_deref(), Some("All good"));
    assert!(done.finished_at.is_some());
    assert!(matches!(
        store.requeue_task(created.id, None).await,
        Err(StoreError::InvalidArgument(_))
    ));
    assert_eq!(
        store
            .finish_task(created.id, TaskStatus::Failed, None, None)
            .await
            .unwrap(),
        None,
        "only running tasks finish"
    );

    let other = store.create_task(task("second")).await.unwrap();
    let cancelled = store
        .cancel_task(other.id, "not needed")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cancelled.status, TaskStatus::Cancelled);
    assert_eq!(cancelled.error.as_deref(), Some("not needed"));
    // Final tasks are returned unchanged.
    let again = store.cancel_task(created.id, "x").await.unwrap().unwrap();
    assert_eq!(again.status, TaskStatus::Succeeded);
    assert_eq!(store.cancel_task(999, "x").await.unwrap(), None);

    let page = store
        .list_tasks(TaskQuery {
            limit: Some(1),
            ..TaskQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(page.tasks[0].id, other.id);
    assert_eq!(page.next_before_id, Some(other.id));
    let succeeded = store
        .list_tasks(TaskQuery {
            status: Some(TaskStatus::Succeeded),
            ..TaskQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(succeeded.tasks.len(), 1);
}

#[tokio::test]
async fn tasks_round_trip_their_owner() {
    use symphony_store::{NewTask, TaskQuery};
    let store = memory();
    let owned = store
        .create_task(NewTask {
            prompt: "owned".into(),
            owner: Some("alice".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(owned.owner.as_deref(), Some("alice"));
    // A task created without an owner (the single-user mode) has none.
    let anon = store.create_task(task("anonymous")).await.unwrap();
    assert_eq!(anon.owner, None);

    // The owner survives get and list, not just the create response.
    assert_eq!(
        store.get_task(owned.id).await.unwrap().unwrap().owner,
        Some("alice".into())
    );
    let page = store.list_tasks(TaskQuery::default()).await.unwrap();
    let fetched = page.tasks.iter().find(|t| t.id == owned.id).unwrap();
    assert_eq!(fetched.owner.as_deref(), Some("alice"));
}

#[tokio::test]
async fn interrupted_tasks_are_queued_again_and_a_disabled_store_holds_none() {
    use symphony_store::TaskStatus;
    let store = memory();
    let created = store.create_task(task("x")).await.unwrap();
    store.start_task(created.id).await.unwrap();
    assert_eq!(store.requeue_interrupted_tasks().await.unwrap(), 1);
    let task_now = store.get_task(created.id).await.unwrap().unwrap();
    assert_eq!(task_now.status, TaskStatus::Queued);
    assert!(store.create_task(task("  ")).await.is_err());
    assert!(matches!(
        Store::disabled().create_task(task("x")).await,
        Err(StoreError::Unavailable)
    ));
}

#[tokio::test]
async fn leases_are_exclusive_renewable_and_expire() {
    let store = memory();
    let ttl = Duration::from_secs(60);
    assert!(
        store
            .acquire_lease("issue-1", "replica-a", ttl)
            .await
            .unwrap()
    );
    assert!(
        !store
            .acquire_lease("issue-1", "replica-b", ttl)
            .await
            .unwrap(),
        "a live lease of another replica is refused"
    );
    assert!(
        store
            .acquire_lease("issue-1", "replica-a", ttl)
            .await
            .unwrap(),
        "the holder may take it again"
    );
    assert_eq!(
        store.lease_holder("issue-1").await.unwrap().as_deref(),
        Some("replica-a")
    );
    assert_eq!(
        store
            .renew_leases("replica-a", vec!["issue-1".into(), "unheld".into()], ttl)
            .await
            .unwrap(),
        vec!["issue-1".to_owned()],
        "only the keys still held"
    );
    assert_eq!(
        store
            .renew_leases("replica-b", vec!["issue-1".into()], ttl)
            .await
            .unwrap(),
        Vec::<String>::new(),
        "renewing is for the holder only"
    );
    store.release_lease("issue-1", "replica-b").await.unwrap();
    assert!(
        store.lease_holder("issue-1").await.unwrap().is_some(),
        "not b's to release"
    );
    store.release_lease("issue-1", "replica-a").await.unwrap();
    assert!(
        store
            .acquire_lease("issue-1", "replica-b", ttl)
            .await
            .unwrap()
    );

    // An expired lease is free for anyone.
    assert!(
        store
            .acquire_lease("issue-2", "replica-a", Duration::ZERO)
            .await
            .unwrap()
    );
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(store.lease_holder("issue-2").await.unwrap(), None);
    assert!(
        store
            .acquire_lease("issue-2", "replica-b", ttl)
            .await
            .unwrap()
    );

    assert!(
        store
            .acquire_lease("issue-3", "replica-b", ttl)
            .await
            .unwrap()
    );
    assert_eq!(store.release_owner_leases("replica-b").await.unwrap(), 3);
    assert_eq!(store.lease_holder("issue-3").await.unwrap(), None);
}

#[tokio::test]
async fn recovery_leaves_work_with_a_live_lease_alone() {
    use symphony_store::{NewTask, TaskStatus};
    let store = memory();
    let ttl = Duration::from_secs(60);
    // Replica A is alive and runs issue 1 and task 1; replica B died while running issue 2.
    let live = store
        .start_run(NewRun::new("issue-1", "MT-1"))
        .await
        .unwrap();
    store.acquire_lease("issue-1", "a", ttl).await.unwrap();
    let dead = store
        .start_run(NewRun::new("issue-2", "MT-2"))
        .await
        .unwrap();
    store
        .acquire_lease("issue-2", "b", Duration::ZERO)
        .await
        .unwrap();
    let task = store
        .create_task(NewTask {
            prompt: "x".into(),
            ..NewTask::default()
        })
        .await
        .unwrap();
    store.start_task(task.id).await.unwrap();
    store
        .acquire_lease(format!("task:{}", task.id), "a", ttl)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;

    assert_eq!(store.mark_interrupted_runs().await.unwrap(), 1);
    assert_eq!(
        store.get_run(live).await.unwrap().unwrap().status,
        RunStatus::Running
    );
    assert_eq!(
        store.get_run(dead).await.unwrap().unwrap().status,
        RunStatus::Cancelled
    );
    assert_eq!(store.requeue_interrupted_tasks().await.unwrap(), 0);
    store
        .release_lease(format!("task:{}", task.id), "a")
        .await
        .unwrap();
    assert_eq!(store.requeue_interrupted_tasks().await.unwrap(), 1);
    assert_eq!(
        store.get_task(task.id).await.unwrap().unwrap().status,
        TaskStatus::Queued
    );
}

#[tokio::test]
async fn a_task_is_started_by_one_claimant_only() {
    use symphony_store::NewTask;
    let store = memory();
    let task = store
        .create_task(NewTask {
            prompt: "x".into(),
            ..NewTask::default()
        })
        .await
        .unwrap();
    let (a, b) = tokio::join!(store.start_task(task.id), store.start_task(task.id));
    assert_eq!(
        [a.unwrap(), b.unwrap()]
            .iter()
            .filter(|t| t.is_some())
            .count(),
        1
    );
}

#[tokio::test]
async fn unblocking_cannot_grow_a_prompt_past_the_limit() {
    use symphony_store::{MAX_TASK_PROMPT_BYTES, NewTask, TaskStatus};
    let store = memory();
    let task = store
        .create_task(NewTask {
            prompt: "x".repeat(MAX_TASK_PROMPT_BYTES - 10),
            ..NewTask::default()
        })
        .await
        .unwrap();
    store.start_task(task.id).await.unwrap();
    store
        .finish_task(
            task.id,
            TaskStatus::Blocked,
            None,
            Some("needs input".into()),
        )
        .await
        .unwrap();
    assert!(matches!(
        store
            .requeue_task(task.id, Some("a reply that is too long".into()))
            .await,
        Err(StoreError::InvalidArgument(_))
    ));
    let still = store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(still.status, TaskStatus::Blocked);
}

fn after(prompt: &str, depends_on: &[i64]) -> symphony_store::NewTask {
    symphony_store::NewTask {
        depends_on: depends_on.to_vec(),
        ..task(prompt)
    }
}

#[tokio::test]
async fn dependants_wait_for_their_dependencies_to_succeed() {
    use symphony_store::{TaskQuery, TaskStatus};
    let store = memory();
    let build = store.create_task(task("build")).await.unwrap();
    let lint = store.create_task(task("lint")).await.unwrap();
    // Duplicates are ignored; ids come back sorted.
    let deploy = store
        .create_task(after("deploy", &[lint.id, build.id, build.id]))
        .await
        .unwrap();
    assert_eq!(deploy.status, TaskStatus::Waiting);
    assert_eq!(deploy.depends_on, vec![build.id, lint.id]);
    let waiting = store
        .list_tasks(TaskQuery {
            status: Some(TaskStatus::Waiting),
            ..TaskQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(waiting.tasks.len(), 1);
    assert_eq!(waiting.tasks[0].depends_on, vec![build.id, lint.id]);
    let queued: Vec<i64> = store
        .queued_tasks(10)
        .await
        .unwrap()
        .iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(
        queued,
        vec![build.id, lint.id],
        "a waiting task is not dispatched"
    );
    assert_eq!(store.start_task(deploy.id).await.unwrap(), None);

    for dependency in [build.id, lint.id] {
        store.start_task(dependency).await.unwrap().unwrap();
        store
            .finish_task(dependency, TaskStatus::Succeeded, Some("ok".into()), None)
            .await
            .unwrap();
    }
    let ready = store.get_task(deploy.id).await.unwrap().unwrap();
    assert_eq!(ready.status, TaskStatus::Queued);
    assert_eq!(store.queued_tasks(10).await.unwrap()[0].id, deploy.id);
    assert!(store.start_task(deploy.id).await.unwrap().is_some());
}

#[tokio::test]
async fn a_failed_dependency_fails_its_dependants_transitively() {
    use symphony_store::TaskStatus;
    let store = memory();
    let a = store.create_task(task("a")).await.unwrap();
    let b = store.create_task(after("b", &[a.id])).await.unwrap();
    let c = store.create_task(after("c", &[b.id])).await.unwrap();
    let other = store.create_task(task("other")).await.unwrap();
    store.start_task(a.id).await.unwrap();
    store
        .finish_task(a.id, TaskStatus::Failed, None, Some("boom".into()))
        .await
        .unwrap();
    for (id, failed_on) in [(b.id, a.id), (c.id, b.id)] {
        let task = store.get_task(id).await.unwrap().unwrap();
        assert_eq!(task.status, TaskStatus::Failed);
        assert_eq!(
            task.error,
            Some(format!("dependency task-{failed_on} did not succeed"))
        );
        assert!(task.finished_at.is_some());
    }
    assert_eq!(
        store.get_task(other.id).await.unwrap().unwrap().status,
        TaskStatus::Queued
    );
    assert_eq!(store.settle_task_dependencies().await.unwrap(), 0);

    // A new dependant of a failed task is refused; so is unblocking one before its dependency.
    assert!(matches!(
        store.create_task(after("d", &[a.id])).await,
        Err(StoreError::Conflict(message)) if message.contains(&format!("task-{}", a.id))
    ));
    assert!(matches!(
        store.requeue_task(b.id, None).await,
        Err(StoreError::Conflict(_))
    ));
    assert!(matches!(
        store.create_task(after("e", &[9_999])).await,
        Err(StoreError::InvalidArgument(message)) if message.contains("9999")
    ));
    // Unblocking the dependency, then the dependant, makes it wait again.
    store.requeue_task(a.id, None).await.unwrap();
    let b = store.requeue_task(b.id, None).await.unwrap().unwrap();
    assert_eq!(b.status, TaskStatus::Waiting);

    // Cancelling a waiting task fails its own dependants.
    let f = store.create_task(after("f", &[b.id])).await.unwrap();
    store.cancel_task(b.id, "not needed").await.unwrap();
    assert_eq!(
        store.get_task(f.id).await.unwrap().unwrap().status,
        TaskStatus::Failed
    );
    let states = store.task_states(vec![a.id, b.id, 9_999]).await.unwrap();
    assert_eq!(
        states,
        vec![(a.id, TaskStatus::Queued), (b.id, TaskStatus::Cancelled)]
    );
}

fn retrying(prompt: &str, retry: symphony_store::TaskRetry) -> symphony_store::NewTask {
    symphony_store::NewTask {
        retry,
        ..task(prompt)
    }
}

/// Starts `id` as `owner` would (the dispatch lease first, then the claim) and returns the fence
/// of that run.
async fn start_as(store: &Store, id: i64, owner: &str) -> symphony_store::TaskFence {
    assert!(
        store
            .acquire_lease(format!("task:{id}"), owner, Duration::from_secs(60))
            .await
            .unwrap()
    );
    let started = store.start_task(id).await.unwrap().unwrap();
    symphony_store::TaskFence {
        owner: owner.to_owned(),
        attempt: started.attempts,
    }
}

#[tokio::test]
async fn failed_runs_are_retried_by_the_task_policy() {
    use symphony_store::{TaskFailure, TaskFence, TaskRetry, TaskStatus};
    let store = memory();
    let fail = |id: i64, failure: TaskFailure, run: TaskFence| {
        store.finish_task_run(
            id,
            TaskStatus::Failed,
            None,
            Some("agent exited: boom".into()),
            Some(failure),
            run,
        )
    };
    // A long backoff: queued again, but not dispatched before it is over.
    let slow = store
        .create_task(retrying(
            "slow",
            TaskRetry {
                max_attempts: 2,
                backoff_ms: 60_000,
                max_backoff_ms: 60_000,
                on: vec![TaskFailure::Error],
            },
        ))
        .await
        .unwrap();
    let run = start_as(&store, slow.id, "a").await;
    let queued = fail(slow.id, TaskFailure::Error, run)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(queued.status, TaskStatus::Queued);
    assert_eq!(queued.failed_attempts, 1);
    assert_eq!(queued.error.as_deref(), Some("agent exited: boom"));
    let due = queued.next_attempt_at.unwrap() - Utc::now();
    assert!(due > ChronoDuration::seconds(50), "{due}");
    assert!(store.queued_tasks(10).await.unwrap().is_empty());

    // No backoff: retried until the attempts run out.
    let quick = store
        .create_task(retrying(
            "quick",
            TaskRetry {
                max_attempts: 2,
                backoff_ms: 0,
                max_backoff_ms: 0,
                on: vec![TaskFailure::Error, TaskFailure::Timeout],
            },
        ))
        .await
        .unwrap();
    assert_eq!(
        quick.retry.on,
        vec![TaskFailure::Error, TaskFailure::Timeout]
    );
    let run = start_as(&store, quick.id, "a").await;
    let again = fail(quick.id, TaskFailure::Timeout, run)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (again.status, again.next_attempt_at),
        (TaskStatus::Queued, None)
    );
    assert_eq!(store.queued_tasks(10).await.unwrap()[0].id, quick.id);
    let run = start_as(&store, quick.id, "a").await;
    let failed = fail(quick.id, TaskFailure::Error, run)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(failed.status, TaskStatus::Failed);
    assert_eq!(failed.failed_attempts, 2);
    assert_eq!(failed.attempts, 2);
    assert!(failed.finished_at.is_some());
    // Unblocking gives the policy's attempts back.
    let unblocked = store.requeue_task(quick.id, None).await.unwrap().unwrap();
    assert_eq!(
        (unblocked.status, unblocked.failed_attempts),
        (TaskStatus::Queued, 0)
    );

    // A kind the policy does not retry (the default retries interruptions only) ends the task.
    let plain = store.create_task(task("plain")).await.unwrap();
    assert_eq!(plain.retry, TaskRetry::default());
    let run = start_as(&store, plain.id, "a").await;
    let ended = fail(plain.id, TaskFailure::Error, run)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ended.status, TaskStatus::Failed);
    assert!(matches!(
        store
            .create_task(retrying(
                "bad",
                TaskRetry {
                    max_attempts: 0,
                    ..TaskRetry::default()
                }
            ))
            .await,
        Err(StoreError::InvalidArgument(_))
    ));
}

#[tokio::test]
async fn a_replica_that_lost_the_lease_cannot_write_the_task() {
    use symphony_store::{TaskFence, TaskStatus};
    let store = memory();
    let task_a = store.create_task(task("taken over")).await.unwrap();
    let holder = start_as(&store, task_a.id, "replica-b").await;
    // Replica a's late finish and release are refused: b holds the lease.
    let stale = TaskFence {
        owner: "replica-a".into(),
        attempt: holder.attempt,
    };
    assert_eq!(
        store
            .finish_task_run(
                task_a.id,
                TaskStatus::Succeeded,
                Some("stale".into()),
                None,
                None,
                stale.clone(),
            )
            .await
            .unwrap(),
        None
    );
    let unchanged = store
        .release_task(task_a.id, "stale", Duration::from_secs(600), Some(stale))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (unchanged.status, unchanged.next_attempt_at),
        (TaskStatus::Running, None)
    );
    // The holder's write lands.
    let done = store
        .finish_task_run(
            task_a.id,
            TaskStatus::Succeeded,
            Some("fresh".into()),
            None,
            None,
            holder,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.result.as_deref(), Some("fresh"));
}

/// The same replica runs a task twice (a failure its policy retries). A finish or release of the
/// first run that is repeated after the second started (a write retried after a store error whose
/// first try had in fact been applied) must not touch the second run.
#[tokio::test]
async fn a_write_repeated_after_the_task_started_again_is_refused() {
    use symphony_store::{TaskFailure, TaskFence, TaskRetry, TaskStatus};
    let store = memory();
    let created = store
        .create_task(retrying(
            "again",
            TaskRetry {
                max_attempts: 3,
                backoff_ms: 0,
                max_backoff_ms: 0,
                on: vec![TaskFailure::Error],
            },
        ))
        .await
        .unwrap();
    let fail = |run: TaskFence| {
        store.finish_task_run(
            created.id,
            TaskStatus::Failed,
            None,
            Some("agent exited: boom".into()),
            Some(TaskFailure::Error),
            run,
        )
    };
    let first = start_as(&store, created.id, "a").await;
    let queued = fail(first.clone()).await.unwrap().unwrap();
    assert_eq!(queued.status, TaskStatus::Queued);
    let second = start_as(&store, created.id, "a").await;
    assert_eq!((first.attempt, second.attempt), (1, 2));

    // The first run's writes arrive again while "a" holds the lease for the second run.
    assert_eq!(fail(first.clone()).await.unwrap(), None);
    let unchanged = store
        .release_task(created.id, "stale", Duration::ZERO, Some(first))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (unchanged.status, unchanged.failed_attempts),
        (TaskStatus::Running, 1),
        "the second run is untouched and no failure was counted twice"
    );
    // The second run's own finish lands.
    let done = store
        .finish_task_run(
            created.id,
            TaskStatus::Succeeded,
            Some("ok".into()),
            None,
            None,
            second,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.status, TaskStatus::Succeeded);
}

#[tokio::test]
async fn interrupted_runs_use_up_attempts_and_hand_offs_do_not() {
    use symphony_store::{TaskRetry, TaskStatus};
    let store = memory();
    let interrupted = store.create_task(task("crashy")).await.unwrap();
    // A hand-off (kill switch, shutdown) is not an attempt that failed.
    store.start_task(interrupted.id).await.unwrap();
    let handed = store
        .release_task(
            interrupted.id,
            "shutdown; queued again",
            Duration::ZERO,
            None,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            handed.status,
            handed.failed_attempts,
            handed.next_attempt_at
        ),
        (TaskStatus::Queued, 0, None)
    );
    // A hand-off with a delay (a provider limit) is not dispatched before it is over.
    let limited = store.create_task(task("limited")).await.unwrap();
    store.start_task(limited.id).await.unwrap().unwrap();
    let waiting = store
        .release_task(
            limited.id,
            "agent_rate_limited",
            Duration::from_secs(600),
            None,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (waiting.status, waiting.failed_attempts),
        (TaskStatus::Queued, 0)
    );
    let due = waiting.next_attempt_at.unwrap() - Utc::now();
    assert!(due > ChronoDuration::seconds(590), "{due}");
    let queued = store.queued_tasks(10).await.unwrap();
    assert_eq!(
        queued.iter().map(|t| t.id).collect::<Vec<_>>(),
        [interrupted.id]
    );
    // The default policy allows three attempts; the third interruption fails the task.
    for round in 1..=3u32 {
        store.start_task(interrupted.id).await.unwrap().unwrap();
        assert_eq!(store.requeue_interrupted_tasks().await.unwrap(), 1);
        let now = store.get_task(interrupted.id).await.unwrap().unwrap();
        assert_eq!(now.failed_attempts, round);
        if round < 3 {
            assert_eq!(now.status, TaskStatus::Queued);
            assert_eq!(
                now.next_attempt_at, None,
                "an interruption is retried at once"
            );
        } else {
            assert_eq!(now.status, TaskStatus::Failed);
            assert_eq!(
                now.error.as_deref(),
                Some("interrupted by restart; no attempts left")
            );
        }
    }
    // A policy without `interrupted` fails at the first interruption.
    let strict = store
        .create_task(retrying(
            "strict",
            TaskRetry {
                on: Vec::new(),
                ..TaskRetry::default()
            },
        ))
        .await
        .unwrap();
    store.start_task(strict.id).await.unwrap();
    store.requeue_interrupted_tasks().await.unwrap();
    assert_eq!(
        store.get_task(strict.id).await.unwrap().unwrap().status,
        TaskStatus::Failed
    );
}

/// `Display` of a `postgres::Error` says only `db error`, and that of its cause adds `DETAIL`, which
/// quotes row values. The store reports the code and the message.
#[test]
fn a_postgres_server_error_gives_its_code_and_message_without_row_values() {
    let Ok(url) = std::env::var("SYMPHONY_TEST_POSTGRES_URL") else {
        return;
    };
    let mut client = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    client
        .batch_execute("CREATE TEMP TABLE unique_values (value TEXT PRIMARY KEY)")
        .unwrap();
    let insert = "INSERT INTO unique_values VALUES ('row-value')";
    client.batch_execute(insert).unwrap();
    let err = client.batch_execute(insert).unwrap_err();
    assert_eq!(err.to_string(), "db error");
    let reported = StoreError::from(err).to_string();
    assert!(
        reported.starts_with("store_postgres_error: 23505: duplicate key"),
        "{reported}"
    );
    assert!(!reported.contains("row-value"), "{reported}");
}
