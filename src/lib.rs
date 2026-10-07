//! Valkey implementation of the cmmr scoped storage contract, plus cthl's Store.
#![forbid(unsafe_code)]
mod network;
mod throttle;
pub use cmmr;
use cmmr::*;
pub use cthl;
pub use network::{Health, Network, RedisNetwork, StartupError, Warning};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};
pub use throttle::ThrottleStore;

pub(crate) const THROTTLE: &str = include_str!("throttle.lua");
const MAX_WIRE_WORK_BYTES: usize = 4 * 1024 * 1024;

const STORAGE: &str = include_str!("storage.lua");

pub(crate) struct Flight<'a> {
    pub state: &'a AtomicU8,
    pub armed: bool,
}
impl Drop for Flight<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self
                .state
                .compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst);
        }
    }
}

/// One scoped adapter. Opening performs Checking; only a verified connection
/// becomes Ready. Only an uncertain CAS or generation deletion fences the
/// handle on cancellation. Corrupt responses and changed backends always fence.
pub struct Valkey<N, C> {
    pub(crate) network: Arc<N>,
    clock: C,
    scope: Scope,
    limits: Limits,
    pub(crate) prefix: String,
    pub(crate) run_id: String,
    pub(crate) status: AtomicU8,
    warnings: Vec<Warning>,
}
impl<N, C> fmt::Debug for Valkey<N, C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Valkey([REDACTED])")
    }
}
impl<N: Network, C: Clock> Valkey<N, C> {
    pub async fn open(
        network: Arc<N>,
        scope: Scope,
        limits: Limits,
        clock: C,
    ) -> Result<Self, Error> {
        Scope::new(scope.community(), scope.incarnation())?;
        let limits = limits.validate()?;
        // Bound Lua decode work and reply memory before any operation is accepted.
        // Base64 has constant expansion; metadata includes every bounded name.
        let wire_record =
            limits.value_bytes.div_ceil(3) * 4 + (limits.indexes_per_record + 2) * 132 + 512;
        if wire_record * limits.page.max(limits.batch) > MAX_WIRE_WORK_BYTES {
            return Err(Error::Invalid);
        }
        let health = network.health().await?;
        let prefix = format!("cvlk:v1:{{{}:{}}}", scope.community(), scope.incarnation());
        Ok(Self {
            network,
            clock,
            scope,
            limits,
            prefix,
            run_id: health.run_id,
            status: AtomicU8::new(1),
            warnings: health.warnings,
        })
    }
    /// Always inspect/forward these static warnings at service startup.
    /// Persistence is tolerated, never reconfigured or used as a refusal reason.
    pub fn warnings(&self) -> &[Warning] {
        &self.warnings
    }
    /// Recheck after a lost reply, then reconcile current revisions. Restarted
    /// Valkey needs a fresh service incarnation, not reopen of the old handle.
    pub async fn reopen(&self) -> Result<Vec<Warning>, Error> {
        if self.state() == State::Closed {
            return Err(Error::Closed);
        }
        let health = self.network.health().await?;
        if health.run_id != self.run_id {
            return Err(Error::Unavailable);
        }
        self.status
            .compare_exchange(2, 1, Ordering::SeqCst, Ordering::SeqCst)
            .ok();
        Ok(health.warnings)
    }
    pub(crate) async fn execute(
        &self,
        script: &'static str,
        mut request: Value,
    ) -> Result<Reply, Error> {
        match self.state() {
            State::Closed => return Err(Error::Closed),
            State::Unavailable => return Err(Error::Unavailable),
            State::Ready => {}
        }
        let mut flight = Flight {
            state: &self.status,
            armed: matches!(request["mode"].as_str(), Some("cas" | "delete")),
        };
        request["run_id"] = json!(self.run_id);
        request["prefix"] = json!(self.prefix);
        let response = self
            .network
            .invoke(
                script,
                &format!("{}:meta", self.prefix),
                &request.to_string(),
            )
            .await?;
        let reply: Reply = serde_json::from_str(&response).map_err(|_| {
            self.status.store(2, Ordering::SeqCst);
            Error::Corrupt
        })?;
        if reply.code == "corrupt" || reply.code == "unavailable" {
            self.status.store(2, Ordering::SeqCst);
            return Err(Error::Unavailable);
        }
        flight.armed = false;
        match reply.code.as_str() {
            "ok" => Ok(reply),
            "conflict" => Err(Error::Conflict),
            "capacity" => Err(Error::Capacity),
            "expired" => Err(Error::Expired),
            "clock" => Err(Error::ClockRegression),
            "invalid" => Err(Error::Invalid),
            _ => {
                self.status.store(2, Ordering::SeqCst);
                Err(Error::Corrupt)
            }
        }
    }
    fn request(&self, mode: &str) -> Result<(u64, Value), Error> {
        let now = self.clock.now()?;
        if now > MAX_TIME {
            return Err(Error::Invalid);
        }
        Ok((now, json!({"mode":mode,"now":now,"limits":self.limits})))
    }
    fn decode(&self, body: &str) -> Result<Record, Error> {
        let decoded = (|| {
            let wire: WireRecord = serde_json::from_str(body).map_err(|_| Error::Corrupt)?;
            let record = wire.decode()?;
            record.validate(self.limits).map_err(|_| Error::Corrupt)?;
            Ok(record)
        })();
        if decoded.is_err() {
            self.status.store(2, Ordering::SeqCst);
        }
        decoded
    }
}
// Exactly one stored metadata object. Binary payloads never become JSON number
// arrays or a second nested JSON document inside Lua.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRecord {
    key: String,
    generation: String,
    revision: String,
    deadline: Deadline,
    value: String,
    #[serde(default)]
    indexes: Vec<String>,
}
impl WireRecord {
    fn decode(self) -> Result<Record, Error> {
        let revision = data_encoding::HEXLOWER
            .decode(self.revision.as_bytes())
            .map_err(|_| Error::Corrupt)?
            .try_into()
            .map_err(|_| Error::Corrupt)?;
        let value = data_encoding::BASE64URL_NOPAD
            .decode(self.value.as_bytes())
            .map_err(|_| Error::Corrupt)?;
        Ok(Record {
            key: self.key,
            generation: self.generation,
            revision: Revision(revision),
            deadline: self.deadline,
            value,
            indexes: self.indexes,
        })
    }
}
#[derive(Deserialize)]
pub(crate) struct Reply {
    pub code: String,
    #[serde(default)]
    pub items: BTreeMap<String, String>,
    #[serde(default)]
    pub count: usize,
    #[serde(default)]
    pub now: u64,
    #[serde(default)]
    pub decision: String,
    #[serde(default)]
    pub seconds: u64,
    #[serde(default)]
    pub nanos: u32,
}
pub(crate) fn hex(bytes: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(bytes)
}
impl<N: Network, C: Clock> Store for Valkey<N, C> {
    fn state(&self) -> State {
        match self.status.load(Ordering::SeqCst) {
            0 => State::Closed,
            1 => State::Ready,
            _ => State::Unavailable,
        }
    }
    async fn get(&self, key: &str) -> Result<Option<Record>, Error> {
        validate_name(key)?;
        let (_, mut request) = self.request("get")?;
        request["key"] = json!(key);
        let reply = self.execute(STORAGE, request).await?;
        let record = reply
            .items
            .values()
            .next()
            .map(|v| self.decode(v))
            .transpose()?;
        if record
            .as_ref()
            .is_some_and(|r| r.key != key || r.deadline.unix_ms() <= reply.now)
        {
            self.status.store(2, Ordering::SeqCst);
            return Err(Error::Corrupt);
        }
        Ok(record)
    }
    async fn check_current(&self, batch: &[Check]) -> Result<(), Error> {
        let (now, mut request) = self.request("check")?;
        validate_checks(batch, self.limits, now)?;
        request["batch"] = json!(
            batch
                .iter()
                .map(|c| json!({
                    "key": c.key,
                    "revision": hex(&c.revision.0),
                    "deadline": c.deadline.unix_ms(),
                }))
                .collect::<Vec<_>>()
        );
        self.execute(STORAGE, request).await?;
        Ok(())
    }
    async fn compare_exchange(&self, batch: &[Write]) -> Result<(), Error> {
        let (now, mut request) = self.request("cas")?;
        validate_batch(batch, self.limits, now)?;
        request["batch"]=json!(batch.iter().map(|w|json!({
            "key":w.record.key,"generation":w.record.generation,"revision":hex(&w.record.revision.0),
            "expected":w.expected.map(|r|hex(&r.0)),"deadline":w.record.deadline.unix_ms(),"indexes":w.record.indexes,
            "value":data_encoding::BASE64URL_NOPAD.encode(&w.record.value)
        })).collect::<Vec<_>>());
        self.execute(STORAGE, request).await?;
        Ok(())
    }
    async fn delete_generation(&self, generation: &str) -> Result<usize, Error> {
        validate_name(generation)?;
        let (_, mut request) = self.request("delete")?;
        request["generation"] = json!(generation);
        Ok(self.execute(STORAGE, request).await?.count)
    }
    async fn page(
        &self,
        index: &str,
        cursor: Option<&Cursor>,
        limit: usize,
    ) -> Result<Page, Error> {
        validate_name(index)?;
        if limit == 0 || limit > self.limits.page {
            return Err(Error::Invalid);
        }
        let (now, mut request) = self.request("page")?;
        let deadline = if let Some(cursor) = cursor {
            cursor.check(&self.scope, index, now, self.limits)?;
            cursor.deadline()
        } else {
            // request bounds time by MAX_TIME; validated TTL is at most a year.
            // Their sum fits u64; Deadline still enforces MAX_TIME.
            Deadline::new(now + self.limits.ttl_ms)?
        };
        request["index"] = json!(index);
        request["after"] = json!(cursor.map_or("", Cursor::after));
        request["limit"] = json!(limit);
        request["cursor_deadline"] = json!(deadline.unix_ms());
        let reply = self.execute(STORAGE, request).await?;
        let records: Vec<Record> = reply
            .items
            .values()
            .map(|body| self.decode(body))
            .collect::<Result<_, _>>()?;
        if records
            .iter()
            .any(|r| r.deadline.unix_ms() <= reply.now || !r.indexes.iter().any(|i| i == index))
        {
            self.status.store(2, Ordering::SeqCst);
            return Err(Error::Corrupt);
        }
        let next = if records.len() == limit {
            records
                .last()
                .map(|r| Cursor::new(self.scope.clone(), index.into(), r.position(), deadline))
        } else {
            None
        };
        Ok(Page { records, next })
    }
    async fn maintain(&self) -> Result<usize, Error> {
        Ok(self
            .execute(STORAGE, self.request("maintain")?.1)
            .await?
            .count)
    }
    fn close(&self) {
        self.status.store(0, Ordering::SeqCst);
    }
}
