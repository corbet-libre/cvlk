use cmmr::{conformance::*, *};
use cvlk::{Health, Network, RedisNetwork, ThrottleStore, Valkey, Warning};
use std::{
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Notify;

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}
async fn connect() -> redis::aio::MultiplexedConnection {
    let client =
        redis::Client::open(std::env::var("VALKEY_URL").expect("CI must supply disposable Valkey"))
            .unwrap();
    for _ in 0..50 {
        if let Ok(connection) = client.get_multiplexed_async_connection().await {
            return connection;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("disposable Valkey did not become ready within five seconds")
}

async fn config(connection: &mut redis::aio::MultiplexedConnection, key: &str, value: &str) {
    redis::cmd("CONFIG")
        .arg("SET")
        .arg(key)
        .arg(value)
        .query_async::<()>(connection)
        .await
        .unwrap();
}
struct FaultNetwork {
    real: RedisNetwork,
    mode: AtomicU8,
    committed: Notify,
}
impl Network for FaultNetwork {
    async fn health(&self) -> Result<Health, Error> {
        self.real.health().await
    }
    async fn invoke(
        &self,
        script: &'static str,
        key: &str,
        request: &str,
    ) -> Result<String, Error> {
        let mode = self.mode.load(Ordering::SeqCst);
        if mode == 2 {
            return Err(Error::Unavailable);
        }
        let reply = self.real.invoke(script, key, request).await?;
        if mode == 1 {
            return Err(Error::Unavailable);
        }
        if mode == 3 {
            self.committed.notify_one();
            std::future::pending::<()>().await;
        }
        // Corrupt only replies after the actual production script executed.
        // No replacement storage or accepting domain verifier exists here.
        if mode == 4 {
            return Ok("[".into());
        }
        let mut value: serde_json::Value = serde_json::from_str(&reply).unwrap();
        match mode {
            5 => value["code"] = "unknown".into(),
            6 => value["code"] = "unavailable".into(),
            7 => value["items"]["item"] = "{".into(),
            8..=11 | 13 | 14 => {
                let mut body = write("entry", "g", 1, value["now"].as_u64().unwrap() + 5000).record;
                match mode {
                    8 | 14 => body.revision = Revision([0; 16]),
                    9 => body.key = "wrong".into(),
                    10 | 13 => body.deadline = Deadline::new(1).unwrap(),
                    _ => body.indexes = vec!["other".into()],
                }
                value["items"] = serde_json::json!({"item":wire_body(&body)});
            }
            12 => value["decision"] = "unknown".into(),
            15..=17 => {
                let record = write("entry", "g", 1, value["now"].as_u64().unwrap() + 5000).record;
                let mut body: serde_json::Value =
                    serde_json::from_str(&wire_body(&record)).unwrap();
                match mode {
                    15 => body["revision"] = "z".into(),
                    16 => body["revision"] = "ab".into(),
                    _ => body["value"] = "!".into(),
                }
                value["items"] = serde_json::json!({"item":body.to_string()});
            }
            _ => {}
        }
        Ok(value.to_string())
    }
}
fn wire_body(record: &Record) -> String {
    serde_json::json!({"key":record.key,"generation":record.generation,
        "revision":data_encoding::HEXLOWER.encode(&record.revision.0),
        "deadline":record.deadline,"value":data_encoding::BASE64URL_NOPAD.encode(&record.value),
        "indexes":record.indexes})
    .to_string()
}
fn controlled(
    connection: redis::aio::MultiplexedConnection,
    clock: TestClock,
) -> Arc<ControlledTime> {
    Arc::new(ControlledTime {
        real: RedisNetwork::new(connection.clone(), Duration::from_secs(5)).unwrap(),
        connection,
        clock,
    })
}
// Reconnect to the actual disposable backend so run-id changes are observable.
struct Reconnecting;
impl Network for Reconnecting {
    async fn health(&self) -> Result<Health, Error> {
        RedisNetwork::new(connect().await, Duration::from_secs(5))?
            .health()
            .await
    }
    async fn invoke(
        &self,
        script: &'static str,
        key: &str,
        request: &str,
    ) -> Result<String, Error> {
        RedisNetwork::new(connect().await, Duration::from_secs(5))?
            .invoke(script, key, request)
            .await
    }
}
struct MissingClock;
impl Clock for MissingClock {
    fn now(&self) -> Result<u64, Error> {
        Err(Error::Unavailable)
    }
}
// Overrides only the network's shared server clock. All storage and rate logic
// still executes in the real disposable Valkey, never in a success mock.
struct ControlledTime {
    connection: redis::aio::MultiplexedConnection,
    real: RedisNetwork,
    clock: TestClock,
}
impl Network for ControlledTime {
    async fn health(&self) -> Result<Health, Error> {
        self.real.health().await
    }
    async fn invoke(
        &self,
        script: &'static str,
        key: &str,
        request: &str,
    ) -> Result<String, Error> {
        let now = self.clock.now()?;
        let script = script.replace(
            "local t = redis.call('TIME')",
            &format!("local t = {{'{}','{}'}}", now / 1000, (now % 1000) * 1000),
        );
        redis::Script::new(&script)
            .key(key)
            .arg(request)
            .invoke_async(&mut self.connection.clone())
            .await
            .map_err(|_| Error::Unavailable)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_backend_acceptance() {
    let mut connection = connect().await;
    config(&mut connection, "save", "").await;
    config(&mut connection, "appendonly", "no").await;
    config(&mut connection, "maxmemory-policy", "noeviction").await;
    let real = Arc::new(RedisNetwork::new(connection.clone(), Duration::from_secs(5)).unwrap());
    let start = unix_ms();
    let clock = TestClock::new(start + 120_000);
    let shared_time = controlled(connection.clone(), clock.clone());
    let a = Valkey::open(
        shared_time.clone(),
        Scope::new("a", "suite").unwrap(),
        limits(),
        clock.clone(),
    )
    .await
    .unwrap();
    let b = Valkey::open(
        shared_time.clone(),
        Scope::new("b", "suite").unwrap(),
        limits(),
        clock.clone(),
    )
    .await
    .unwrap();
    assert!(a.warnings().is_empty());
    run(&a, &b, &clock).await;

    // RDB and AOF are warnings, never refusal. No live service is modified.
    config(&mut connection, "save", "60 1").await;
    let persistent = Valkey::open(
        real.clone(),
        Scope::new("persistent", "suite").unwrap(),
        limits(),
        TestClock::new(start),
    )
    .await
    .unwrap();
    assert_eq!(persistent.warnings(), &[Warning::PersistenceEnabled]);
    persistent
        .compare_exchange(&[write("record", "g", 1, start + 30_000)])
        .await
        .unwrap();
    let health = real.health().await.unwrap();
    assert_eq!(health.warnings, vec![Warning::PersistenceEnabled]);
    config(&mut connection, "save", "").await;
    config(&mut connection, "appendonly", "yes").await;
    assert_eq!(
        real.health().await.unwrap().warnings,
        vec![Warning::PersistenceEnabled]
    );
    config(&mut connection, "appendonly", "no").await;
    config(&mut connection, "maxmemory-policy", "allkeys-lru").await;
    assert!(real.health().await.is_err());
    assert!(matches!(
        real.inspect().await,
        Err(cvlk::StartupError::UnsafeEvictionPolicy)
    ));
    config(&mut connection, "maxmemory-policy", "noeviction").await;

    // Managed-service ACLs can hide CONFIG while INFO still proves no eviction.
    redis::cmd("ACL")
        .arg("SETUSER")
        .arg("restricted")
        .arg("on")
        .arg("nopass")
        .arg("~*")
        .arg("+@all")
        .arg("-config")
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
    let mut restricted = connect().await;
    redis::cmd("AUTH")
        .arg("restricted")
        .arg("")
        .query_async::<()>(&mut restricted)
        .await
        .unwrap();
    let restricted = Arc::new(RedisNetwork::new(restricted, Duration::from_secs(5)).unwrap());
    let unknown = Valkey::open(
        restricted,
        Scope::new("unknown", "suite").unwrap(),
        limits(),
        TestClock::new(start),
    )
    .await
    .unwrap();
    assert_eq!(unknown.warnings(), &[Warning::PersistenceUnknown]);
    unknown
        .compare_exchange(&[write("record", "g", 1, start + 30_000)])
        .await
        .unwrap();

    // Concurrent independent handles contend on the real shared server.
    let race = Arc::new(
        Valkey::open(
            real.clone(),
            Scope::new("race", "suite").unwrap(),
            limits(),
            TestClock::new(start),
        )
        .await
        .unwrap(),
    );
    let skew = Arc::new(
        Valkey::open(
            real.clone(),
            Scope::new("race", "suite").unwrap(),
            limits(),
            TestClock::new(start - 5),
        )
        .await
        .unwrap(),
    );
    let mut joins = Vec::new();
    for n in 1..=32 {
        let race = if n % 2 == 0 {
            race.clone()
        } else {
            skew.clone()
        };
        joins.push(tokio::spawn(async move {
            race.compare_exchange(&[write("entry", "g", n, start + 30_000)])
                .await
        }));
    }
    let mut wins = 0;
    for join in joins {
        match join.await.unwrap() {
            Ok(()) => wins += 1,
            Err(Error::Conflict) => {}
            other => panic!("unexpected race outcome {other:?}"),
        }
    }
    assert_eq!(wins, 1);

    let faults = Arc::new(FaultNetwork {
        real: RedisNetwork::new(connection.clone(), Duration::from_secs(5)).unwrap(),
        mode: AtomicU8::new(1),
        committed: Notify::new(),
    });
    let store = Arc::new(
        Valkey::open(
            faults.clone(),
            Scope::new("fault", "suite").unwrap(),
            limits(),
            TestClock::new(start),
        )
        .await
        .unwrap(),
    );
    assert_eq!(
        store
            .compare_exchange(&[write("lost", "g", 1, start + 30_000)])
            .await,
        Err(Error::Unavailable)
    );
    assert_eq!(store.state(), State::Unavailable);
    faults.mode.store(0, Ordering::SeqCst);
    store.reopen().await.unwrap();
    assert_eq!(
        store.get("lost").await.unwrap().unwrap().revision,
        Revision([1; 16])
    );
    faults.mode.store(2, Ordering::SeqCst);
    assert_eq!(
        store
            .compare_exchange(&[write("absent", "g", 2, start + 30_000)])
            .await,
        Err(Error::Unavailable)
    );
    faults.mode.store(0, Ordering::SeqCst);
    store.reopen().await.unwrap();
    assert!(store.get("absent").await.unwrap().is_none());
    faults.mode.store(3, Ordering::SeqCst);
    let pending = {
        let store = store.clone();
        tokio::spawn(async move {
            store
                .compare_exchange(&[write("cancel", "g", 3, start + 30_000)])
                .await
        })
    };
    faults.committed.notified().await;
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    assert_eq!(store.state(), State::Unavailable);
    faults.mode.store(0, Ordering::SeqCst);
    store.reopen().await.unwrap();
    assert!(store.get("cancel").await.unwrap().is_some());

    // Losing an idempotent read/cleanup/quota reply never takes the store offline.
    for mode in 0..4 {
        faults.mode.store(3, Ordering::SeqCst);
        let target = store.clone();
        let pending = tokio::spawn(async move {
            match mode {
                0 => {
                    target.get("lost").await.unwrap();
                }
                1 => {
                    target.page("visible", None, 2).await.unwrap();
                }
                2 => {
                    target.maintain().await.unwrap();
                }
                _ => {
                    let backend =
                        ThrottleStore::new(target, NonZeroUsize::new(2).unwrap()).unwrap();
                    let quota = cthl::Throttle::new(
                        "fault",
                        [("send", cthl::Limit::new(1, Duration::from_secs(1)).unwrap())],
                        backend,
                    )
                    .unwrap();
                    let _ = quota.check(b"opaque-key", "send").await.unwrap();
                }
            }
        });
        faults.committed.notified().await;
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        assert_eq!(store.state(), State::Ready);
        faults.mode.store(0, Ordering::SeqCst);
        assert!(store.get("lost").await.unwrap().is_some());
    }
    faults.mode.store(3, Ordering::SeqCst);
    let target = store.clone();
    let pending = tokio::spawn(async move { target.delete_generation("missing").await });
    faults.committed.notified().await;
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    assert_eq!(store.state(), State::Unavailable);
    faults.mode.store(0, Ordering::SeqCst);
    store.reopen().await.unwrap();

    // A committed generation deletion with a lost reply fences only its scope.
    let delete_store = Valkey::open(
        faults.clone(),
        Scope::new("lost-delete", "suite").unwrap(),
        limits(),
        TestClock::new(start),
    )
    .await
    .unwrap();
    let original = write("replaced", "doomed", 6, start + 30_000);
    delete_store
        .compare_exchange(&[
            write("doomed-a", "doomed", 7, start + 30_000),
            write("doomed-b", "doomed", 8, start + 30_000),
            original.clone(),
        ])
        .await
        .unwrap();
    let mut replacement = write("replaced", "surviving", 9, start + 30_000);
    replacement.expected = Some(original.record.revision);
    delete_store
        .compare_exchange(std::slice::from_ref(&replacement))
        .await
        .unwrap();
    let other_before = store.get("lost").await.unwrap().unwrap();
    faults.mode.store(1, Ordering::SeqCst);
    assert_eq!(
        delete_store.delete_generation("doomed").await,
        Err(Error::Unavailable)
    );
    assert_eq!(delete_store.state(), State::Unavailable);
    assert_eq!(delete_store.get("replaced").await, Err(Error::Unavailable));
    assert_eq!(store.state(), State::Ready);
    faults.mode.store(0, Ordering::SeqCst);
    assert_eq!(store.get("lost").await.unwrap(), Some(other_before.clone()));
    delete_store.reopen().await.unwrap();
    assert_eq!(delete_store.state(), State::Ready);
    assert_eq!(delete_store.get("doomed-a").await.unwrap(), None);
    assert_eq!(delete_store.get("doomed-b").await.unwrap(), None);
    assert_eq!(
        delete_store.get("replaced").await.unwrap(),
        Some(replacement.record.clone())
    );
    assert_eq!(delete_store.delete_generation("doomed").await.unwrap(), 0);
    assert_eq!(
        delete_store.page("visible", None, 2).await.unwrap().records,
        vec![replacement.record]
    );
    assert_eq!(store.get("lost").await.unwrap(), Some(other_before));

    // Corrupt index type refuses the entire batch, leaving the old record intact.
    redis::cmd("SET")
        .arg("cvlk:v1:{fault:suite}:i:broken")
        .arg("corrupt")
        .arg("PX")
        .arg(5000)
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
    let mut bad = write("bad", "g", 4, start + 30_000);
    bad.record.indexes = vec!["broken".into()];
    assert_eq!(
        store
            .compare_exchange(&[write("orphan", "g", 5, start + 30_000), bad])
            .await,
        Err(Error::Unavailable)
    );
    store.reopen().await.unwrap();
    assert!(store.get("orphan").await.unwrap().is_none());
    assert!(store.get("lost").await.unwrap().is_some());

    // Explicit maintenance removes expired logical capacity before native TTL.
    let cleanup_start = unix_ms() + 120_000;
    let cleanup_clock = TestClock::new(cleanup_start);
    let cleanup = Valkey::open(
        controlled(connection.clone(), cleanup_clock.clone()),
        Scope::new("maintenance", "suite").unwrap(),
        limits(),
        cleanup_clock.clone(),
    )
    .await
    .unwrap();
    assert_eq!(cleanup.maintain().await.unwrap(), 0);
    cleanup
        .compare_exchange(&[write("entry", "g", 1, cleanup_start + 1)])
        .await
        .unwrap();
    // A live anchor keeps the shared clock fence in scope while the first
    // record expires. Physical PXAT remains owned by the actual primary.
    let mut anchor = write("anchor", "anchor", 2, cleanup_start + 10);
    anchor.record.indexes.clear();
    cleanup.compare_exchange(&[anchor]).await.unwrap();
    cleanup_clock.set(cleanup_start + 1);
    assert_eq!(cleanup.maintain().await.unwrap(), 1);
    assert_eq!(cleanup.maintain().await.unwrap(), 0);
    assert!(cleanup.get("entry").await.unwrap().is_none());
    assert!(
        cleanup
            .page("visible", None, 2)
            .await
            .unwrap()
            .records
            .is_empty()
    );

    // Regressing the controlled primary clock while another live record retains
    // the scope fence must not revive the expired record.
    cleanup_clock.set(cleanup_start);
    assert_eq!(cleanup.get("entry").await, Err(Error::ClockRegression));
    cleanup_clock.set(cleanup_start + 1);
    assert!(cleanup.get("entry").await.unwrap().is_none());

    // Native automatic expiration, without application maintenance or a read.
    let at = unix_ms();
    let physical = Valkey::open(
        real.clone(),
        Scope::new("physical", "suite").unwrap(),
        limits(),
        TestClock::new(at),
    )
    .await
    .unwrap();
    physical
        .compare_exchange(&[write("short", "g", 1, at + 250)])
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let keys: Vec<String> = redis::cmd("KEYS")
        .arg("cvlk:v1:{physical:suite}:*")
        .query_async(&mut connection)
        .await
        .unwrap();
    assert!(keys.is_empty(), "every physical key must expire");

    // A new service incarnation cannot recover old presence, even with persistence.
    let fresh = Valkey::open(
        real.clone(),
        Scope::new("race", "fresh").unwrap(),
        limits(),
        TestClock::new(start),
    )
    .await
    .unwrap();
    assert!(fresh.get("entry").await.unwrap().is_none());
    boundary_vectors(connection.clone(), start).await;
    throttle_vectors(connection.clone(), unix_ms() + 120_000).await;
    load_test(real.clone(), unix_ms()).await;
    maximum_page(real.clone()).await;
    let reconnecting = Valkey::open(
        Arc::new(Reconnecting),
        Scope::new("restart-check", "suite").unwrap(),
        limits(),
        TestClock::new(start),
    )
    .await
    .unwrap();
    let restart_at = unix_ms();
    let persistent = Valkey::open(
        real.clone(),
        Scope::new("restore", "old-rollout").unwrap(),
        limits(),
        TestClock::new(restart_at),
    )
    .await
    .unwrap();
    persistent
        .compare_exchange(&[write("entry", "g", 1, restart_at + 50_000)])
        .await
        .unwrap();
    config(&mut connection, "save", "60 1").await;
    redis::cmd("SAVE")
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
    // Actual disposable backend restart, never a deployed service.
    restart_disposable_backend();
    assert_eq!(race.get("entry").await, Err(Error::Unavailable));
    assert!(race.reopen().await.is_err());
    assert_eq!(reconnecting.get("entry").await, Err(Error::Unavailable));
    assert_eq!(reconnecting.state(), State::Unavailable);
    assert_eq!(reconnecting.reopen().await, Err(Error::Unavailable));
    let reconnected = Arc::new(RedisNetwork::new(connect().await, Duration::from_secs(5)).unwrap());
    let reused = Valkey::open(
        reconnected.clone(),
        Scope::new("restore", "old-rollout").unwrap(),
        limits(),
        TestClock::new(unix_ms()),
    )
    .await
    .unwrap();
    // This is the documented deployment error: reusing a saved incarnation can
    // expose still-live bytes. No record is admission or authority by itself.
    assert!(reused.get("entry").await.unwrap().is_some());
    let fresh = Valkey::open(
        reconnected.clone(),
        Scope::new("restore", "new-rollout").unwrap(),
        limits(),
        TestClock::new(unix_ms()),
    )
    .await
    .unwrap();
    assert!(fresh.get("entry").await.unwrap().is_none());
    let restarted = Valkey::open(
        reconnected,
        Scope::new("race", "after-restart").unwrap(),
        limits(),
        TestClock::new(start),
    )
    .await
    .unwrap();
    assert!(restarted.get("entry").await.unwrap().is_none());
}

// Original GitHub service path remains intact. Crow's scoped supervisor owns a
// real native Valkey process and preserves its private RDB directory on restart.
fn restart_disposable_backend() {
    #[cfg(unix)]
    if let Ok(path) = std::env::var("VALKEY_RESTART_SOCKET") {
        use std::io::{Read, Write};
        let mut channel = std::os::unix::net::UnixStream::connect(path).unwrap();
        channel
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        channel
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        channel.write_all(b"restart\n").unwrap();
        channel.shutdown(std::net::Shutdown::Write).unwrap();
        let mut response = Vec::new();
        channel.take(32).read_to_end(&mut response).unwrap();
        assert_eq!(response, b"ready\n");
        return;
    }
    let container =
        std::env::var("VALKEY_CONTAINER").expect("CI supplies its disposable service ID");
    assert!(
        std::process::Command::new("docker")
            .args(["restart", &container])
            .output()
            .unwrap()
            .status
            .success()
    );
}

async fn throttle_vectors(connection: redis::aio::MultiplexedConnection, start: u64) {
    use cthl::{Decision, Limit, Throttle};
    let clock = TestClock::new(start);
    let network = Arc::new(ControlledTime {
        connection: connection.clone(),
        real: RedisNetwork::new(connection, Duration::from_secs(5)).unwrap(),
        clock: clock.clone(),
    });
    let store = Arc::new(
        Valkey::open(
            network,
            Scope::new("quota", "suite").unwrap(),
            limits(),
            clock.clone(),
        )
        .await
        .unwrap(),
    );
    let backend = ThrottleStore::new(store.clone(), NonZeroUsize::new(2).unwrap()).unwrap();
    let interval = Duration::from_nanos(1_500_001);
    let policy = Limit::new(3, interval).unwrap();
    let distributed = Arc::new(Throttle::new("quota", [("send", policy)], backend).unwrap());
    let fake = cthl::FakeRelativeClock::default();
    let memory = Throttle::new(
        "quota",
        [("send", policy)],
        cthl::MemoryStore::with_clock(NonZeroUsize::new(2).unwrap(), fake.clone()),
    )
    .unwrap();
    let mut last = 0;
    for offset in [0, 0, 0, 0, 1, 2, 3, 4, 5, 10, 10, 10, 10, 11, 12, 100] {
        fake.advance(Duration::from_millis(offset - last));
        clock.set(start + offset);
        last = offset;
        assert_eq!(
            distributed.check(b"key", "send").await,
            memory.check(b"key", "send").await
        );
    }
    clock.set(start + 99);
    assert_eq!(
        distributed.check(b"key", "send").await,
        Err(cthl::Error::Store(cthl::StoreError::ClockWentBackwards))
    );
    clock.set(start + 100);
    let changed = Throttle::new(
        "quota",
        [("send", Limit::new(1, Duration::from_secs(1)).unwrap())],
        ThrottleStore::new(store.clone(), NonZeroUsize::new(2).unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        changed.check(b"key", "send").await,
        Err(cthl::Error::Store(cthl::StoreError::PolicyConflict))
    );
    assert_eq!(
        distributed.check(b"other", "send").await.unwrap(),
        Decision::Allowed
    );
    assert_eq!(
        distributed.check(b"capacity", "send").await,
        Err(cthl::Error::Store(cthl::StoreError::CapacityExhausted))
    );
    clock.set(start + 1000);
    let mut jobs = Vec::new();
    for _ in 0..32 {
        let throttle = distributed.clone();
        jobs.push(tokio::spawn(async move {
            throttle.check(b"race", "send").await.unwrap()
        }));
    }
    let mut allowed = 0;
    for job in jobs {
        if job.await.unwrap() == Decision::Allowed {
            allowed += 1;
        }
    }
    assert_eq!(allowed, 3);
    assert_eq!(store.delete_generation("g").await.unwrap(), 0);
    assert!(matches!(
        distributed.check(b"race", "send").await.unwrap(),
        Decision::Denied { .. }
    ));
}
async fn load_test(network: Arc<RedisNetwork>, start: u64) {
    let mut caps = limits();
    caps.records = 2000;
    caps.batch = 100;
    caps.page = 100;
    let store = Valkey::open(
        network,
        Scope::new("load", "suite").unwrap(),
        caps,
        TestClock::new(start),
    )
    .await
    .unwrap();
    let timer = Instant::now();
    for batch in 0..20 {
        let writes: Vec<_> = (0..100)
            .map(|n| {
                write(
                    &format!("key-{:04}", batch * 100 + n),
                    "load",
                    1,
                    start + 30_000,
                )
            })
            .collect();
        store.compare_exchange(&writes).await.unwrap();
    }
    let mut count = 0;
    let mut cursor = None;
    loop {
        let page = store.page("visible", cursor.as_ref(), 100).await.unwrap();
        count += page.records.len();
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(count, 2000);
    assert_eq!(store.delete_generation("load").await.unwrap(), 2000);
    assert!(timer.elapsed() < Duration::from_secs(30));
    println!(
        "2000 records: atomic write, index traversal and deletion in {:?}",
        timer.elapsed()
    );
}

async fn maximum_page(network: Arc<RedisNetwork>) {
    // Two largest legal values exercise the configured 4 MiB wire-work bound.
    // This bounded contract vector is not the separate Crow scale benchmark.
    let mut caps = limits();
    caps.value_bytes = 1_048_576;
    caps.batch = 2;
    let start = unix_ms();
    let store = Valkey::open(
        network.clone(),
        Scope::new("largest", "suite").unwrap(),
        caps,
        TestClock::new(start),
    )
    .await
    .unwrap();
    let mut writes = vec![
        write("a", "g", 1, start + 30_000),
        write("b", "g", 2, start + 30_000),
    ];
    for write in &mut writes {
        write.record.value = vec![255; caps.value_bytes];
    }
    let timer = Instant::now();
    store.compare_exchange(&writes).await.unwrap();
    let page = store.page("visible", None, 2).await.unwrap();
    assert_eq!(page.records.len(), 2);
    assert_eq!(page.records[0].value, writes[0].record.value);
    assert_eq!(page.records[1].value, writes[1].record.value);
    assert!(timer.elapsed() < Duration::from_secs(5));
    store.delete_generation("g").await.unwrap();
    let mut unindexed = write("unindexed", "g", 3, start + 30_000);
    unindexed.record.indexes.clear();
    store
        .compare_exchange(std::slice::from_ref(&unindexed))
        .await
        .unwrap();
    assert_eq!(
        store.get("unindexed").await.unwrap(),
        Some(unindexed.record)
    );
    caps.page = 4;
    assert!(matches!(
        Valkey::open(
            network,
            Scope::new("too-wide", "suite").unwrap(),
            caps,
            TestClock::new(start)
        )
        .await,
        Err(Error::Invalid)
    ));
}

async fn boundary_vectors(connection: redis::aio::MultiplexedConnection, start: u64) {
    assert!(RedisNetwork::new(connection.clone(), Duration::ZERO).is_err());
    assert!(RedisNetwork::new(connection.clone(), Duration::from_secs(61)).is_err());
    let network = Arc::new(RedisNetwork::new(connection.clone(), Duration::from_secs(5)).unwrap());
    assert_eq!(format!("{network:?}"), "RedisNetwork([REDACTED])");
    let health = network.health().await.unwrap();
    assert!(!format!("{health:?}").contains(&health.run_id));
    assert!(
        Valkey::open(
            network.clone(),
            Scope::new("bounds", "suite").unwrap(),
            Limits {
                records: 0,
                ..limits()
            },
            TestClock::new(start)
        )
        .await
        .is_err()
    );
    let bad_scope: Scope =
        serde_json::from_str(r#"{"community":"!","incarnation":"suite"}"#).unwrap();
    assert!(
        Valkey::open(network.clone(), bad_scope, limits(), TestClock::new(start))
            .await
            .is_err()
    );
    let missing_clock = Valkey::open(
        network.clone(),
        Scope::new("missing-clock", "suite").unwrap(),
        limits(),
        MissingClock,
    )
    .await
    .unwrap();
    assert_eq!(missing_clock.get("entry").await, Err(Error::Unavailable));
    let clock = TestClock::new(start);
    let store = Valkey::open(
        network.clone(),
        Scope::new("bounds", "suite").unwrap(),
        limits(),
        clock.clone(),
    )
    .await
    .unwrap();
    assert_eq!(format!("{store:?}"), "Valkey([REDACTED])");
    assert!(store.get("!").await.is_err());
    assert!(store.delete_generation("!").await.is_err());
    assert!(store.page("!", None, 1).await.is_err());
    assert!(store.page("visible", None, 0).await.is_err());
    assert!(store.page("visible", None, 3).await.is_err());
    clock.set(MAX_TIME + 1);
    assert_eq!(store.get("entry").await, Err(Error::Invalid));
    clock.set(MAX_TIME);
    assert!(matches!(
        store.page("visible", None, 1).await,
        Err(Error::Invalid)
    ));
    store.close();
    assert_eq!(store.reopen().await, Err(Error::Closed));
    clock.set(start);
    assert_eq!(store.get("entry").await, Err(Error::Closed));
    for mode in (4..=11).chain([13, 14, 15, 16, 17]) {
        let faults = Arc::new(FaultNetwork {
            real: RedisNetwork::new(connection.clone(), Duration::from_secs(5)).unwrap(),
            mode: AtomicU8::new(mode),
            committed: Notify::new(),
        });
        let store = Valkey::open(
            faults.clone(),
            Scope::new(format!("reply-{mode}"), "suite").unwrap(),
            limits(),
            TestClock::new(start),
        )
        .await
        .unwrap();
        let result = if matches!(mode, 11 | 13 | 14) {
            store.page("visible", None, 1).await.map(|_| ())
        } else {
            store.get("entry").await.map(|_| ())
        };
        assert!(
            matches!(result, Err(Error::Corrupt | Error::Unavailable)),
            "mode {mode}: {result:?}"
        );
        assert_eq!(store.state(), State::Unavailable);
        assert_eq!(store.get("entry").await, Err(Error::Unavailable));
        faults.mode.store(0, Ordering::SeqCst);
        store.reopen().await.unwrap();
        assert!(store.get("entry").await.unwrap().is_none());
    }
    let expired = Valkey::open(
        network.clone(),
        Scope::new("old-time", "suite").unwrap(),
        limits(),
        TestClock::new(1),
    )
    .await
    .unwrap();
    assert_eq!(
        expired.compare_exchange(&[write("entry", "g", 1, 2)]).await,
        Err(Error::Expired)
    );
    // Two legitimate handles with incompatible limits must not silently share a scope.
    let first = Valkey::open(
        network.clone(),
        Scope::new("configuration", "suite").unwrap(),
        limits(),
        TestClock::new(start),
    )
    .await
    .unwrap();
    first
        .compare_exchange(&[write("entry", "g", 1, start + 30_000)])
        .await
        .unwrap();
    let changed = Valkey::open(
        network,
        Scope::new("configuration", "suite").unwrap(),
        Limits {
            records: 3,
            ..limits()
        },
        TestClock::new(start),
    )
    .await
    .unwrap();
    assert_eq!(changed.get("entry").await, Err(Error::Invalid));
    assert_eq!(
        first.get("entry").await.unwrap().unwrap().revision,
        Revision([1; 16])
    );

    use cthl::{Limit, Throttle};
    let faults = Arc::new(FaultNetwork {
        real: RedisNetwork::new(connection, Duration::from_secs(5)).unwrap(),
        mode: AtomicU8::new(0),
        committed: Notify::new(),
    });
    let store = Arc::new(
        Valkey::open(
            faults.clone(),
            Scope::new("quota-bounds", "suite").unwrap(),
            limits(),
            TestClock::new(start),
        )
        .await
        .unwrap(),
    );
    assert!(ThrottleStore::new(store.clone(), NonZeroUsize::new(1_000_001).unwrap()).is_err());
    let backend = || ThrottleStore::new(store.clone(), NonZeroUsize::new(2).unwrap()).unwrap();
    assert_eq!(format!("{:?}", backend()), "ThrottleStore([REDACTED])");
    let policy = Limit::new(1, Duration::from_secs(1)).unwrap();
    let foreign = Throttle::new("different", [("send", policy)], backend()).unwrap();
    assert_eq!(
        foreign.check(b"key", "send").await,
        Err(cthl::Error::Store(cthl::StoreError::Unavailable))
    );
    let long = Throttle::new(
        "quota-bounds",
        [("send", Limit::new(1, Duration::from_secs(60)).unwrap())],
        backend(),
    )
    .unwrap();
    assert_eq!(
        long.check(b"key", "send").await,
        Err(cthl::Error::Store(cthl::StoreError::ClockOverflow))
    );
    let quota = Throttle::new("quota-bounds", [("send", policy)], backend()).unwrap();
    faults.mode.store(12, Ordering::SeqCst);
    assert_eq!(
        quota.check(b"key", "send").await,
        Err(cthl::Error::Store(cthl::StoreError::Unavailable))
    );
    faults.mode.store(0, Ordering::SeqCst);
    store.close();
    assert_eq!(
        quota.check(b"key", "send").await,
        Err(cthl::Error::Store(cthl::StoreError::Unavailable))
    );
}
