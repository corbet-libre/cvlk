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
        Ok(reply)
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
    let start = unix_ms() + 120_000;
    let clock = TestClock::new(start);
    let a = Valkey::open(
        real.clone(),
        Scope::new("a", "suite").unwrap(),
        limits(),
        clock.clone(),
    )
    .await
    .unwrap();
    let b = Valkey::open(
        real.clone(),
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
        .compare_exchange(&[write("record", "g", 1, start + 5000)])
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
        .compare_exchange(&[write("record", "g", 1, start + 5000)])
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
    let mut joins = Vec::new();
    for n in 1..=32 {
        let race = race.clone();
        joins.push(tokio::spawn(async move {
            race.compare_exchange(&[write("entry", "g", n, start + 5000)])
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
            .compare_exchange(&[write("lost", "g", 1, start + 5000)])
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
            .compare_exchange(&[write("absent", "g", 2, start + 5000)])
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
                .compare_exchange(&[write("cancel", "g", 3, start + 5000)])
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

    // Corrupt index type refuses the entire batch, leaving the old record intact.
    redis::cmd("SET")
        .arg("cvlk:v1:{fault:suite}:i:broken")
        .arg("corrupt")
        .arg("PX")
        .arg(5000)
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
    let mut bad = write("bad", "g", 4, start + 5000);
    bad.record.indexes = vec!["broken".into()];
    assert_eq!(
        store
            .compare_exchange(&[write("orphan", "g", 5, start + 5000), bad])
            .await,
        Err(Error::Unavailable)
    );
    store.reopen().await.unwrap();
    assert!(store.get("orphan").await.unwrap().is_none());
    assert!(store.get("lost").await.unwrap().is_some());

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
    throttle_vectors(connection.clone(), start).await;
    load_test(real.clone(), start).await;
    // Actual disposable backend restart, never a deployed service.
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
    assert_eq!(race.get("entry").await, Err(Error::Unavailable));
    assert!(race.reopen().await.is_err());
    let reconnected = Arc::new(RedisNetwork::new(connect().await, Duration::from_secs(5)).unwrap());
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
                    start + 5000,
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
