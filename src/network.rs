use cmmr::Error;
use std::{collections::BTreeMap, fmt, future::Future, sync::LazyLock, time::Duration};

static STORAGE_SCRIPT: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(crate::STORAGE));
static THROTTLE_SCRIPT: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(crate::THROTTLE));

/// Diagnostics carry only configuration classes, never connection credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Warning {
    PersistenceEnabled,
    PersistenceUnknown,
}
/// Startup-only operator diagnostics, without addresses or backend response text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupError {
    Unavailable,
    UnsupportedTopology,
    UnsafeEvictionPolicy,
    InvalidServerIdentity,
}
#[derive(Clone)]
pub struct Health {
    pub run_id: String,
    pub warnings: Vec<Warning>,
}
impl fmt::Debug for Health {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Health")
            .field("warnings", &self.warnings)
            .finish_non_exhaustive()
    }
}
/// Inject the transport to control delay, loss and ambiguous responses. An
/// implementation must execute each supplied script atomically on one primary.
pub trait Network: Send + Sync {
    fn health(&self) -> impl Future<Output = Result<Health, Error>> + Send;
    fn invoke(
        &self,
        script: &'static str,
        key: &str,
        request: &str,
    ) -> impl Future<Output = Result<String, Error>> + Send;
}

/// Reuses the service's supplied multiplexed connection. Configure verified TLS
/// and connection timeouts at its owner. No credentials or sockets are created here.
pub struct RedisNetwork {
    connection: redis::aio::MultiplexedConnection,
    timeout: Duration,
}
impl RedisNetwork {
    pub fn new(
        connection: redis::aio::MultiplexedConnection,
        timeout: Duration,
    ) -> Result<Self, Error> {
        if timeout.is_zero() || timeout > Duration::from_secs(60) {
            return Err(Error::Invalid);
        }
        Ok(Self {
            connection,
            timeout,
        })
    }
    async fn config(&self, name: &str) -> Result<String, Error> {
        let mut connection = self.connection.clone();
        let result: BTreeMap<String, String> = tokio::time::timeout(
            self.timeout,
            redis::cmd("CONFIG")
                .arg("GET")
                .arg(name)
                .query_async(&mut connection),
        )
        .await
        .map_err(|_| Error::Unavailable)?
        .map_err(|_| Error::Unavailable)?;
        result.get(name).cloned().ok_or(Error::Unavailable)
    }
}
impl fmt::Debug for RedisNetwork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RedisNetwork([REDACTED])")
    }
}
impl RedisNetwork {
    /// Explicit startup/maintenance diagnostics. Ordinary operations do not probe.
    pub async fn inspect(&self) -> Result<Health, StartupError> {
        let mut connection = self.connection.clone();
        let info: String = tokio::time::timeout(
            self.timeout,
            redis::cmd("INFO")
                .arg("server")
                .arg("memory")
                .query_async(&mut connection),
        )
        .await
        .map_err(|_| StartupError::Unavailable)?
        .map_err(|_| StartupError::Unavailable)?;
        let run_id = validate_info(&info)?;
        let warnings = match (self.config("save").await, self.config("appendonly").await) {
            (Ok(save), Ok(aof)) if save.is_empty() && aof == "no" => vec![],
            (Ok(_), Ok(_)) => vec![Warning::PersistenceEnabled],
            _ => vec![Warning::PersistenceUnknown],
        };
        Ok(Health { run_id, warnings })
    }
}
impl Network for RedisNetwork {
    async fn health(&self) -> Result<Health, Error> {
        self.inspect().await.map_err(|_| Error::Unavailable)
    }
    async fn invoke(
        &self,
        script: &'static str,
        key: &str,
        request: &str,
    ) -> Result<String, Error> {
        let mut connection = self.connection.clone();
        let other;
        let cached = if script == crate::STORAGE {
            &*STORAGE_SCRIPT
        } else if script == crate::THROTTLE {
            &*THROTTLE_SCRIPT
        } else {
            other = redis::Script::new(script);
            &other
        };
        tokio::time::timeout(
            self.timeout,
            cached.key(key).arg(request).invoke_async(&mut connection),
        )
        .await
        .map_err(|_| Error::Unavailable)?
        .map_err(|_| Error::Unavailable)
    }
}

// Shared parsing of the actual server INFO response and damaged-response tests.
fn validate_info(info: &str) -> Result<String, StartupError> {
    // This multi-key atomic adapter requires one primary, never cluster mode.
    if !info
        .lines()
        .any(|line| line.trim() == "server_mode:standalone")
    {
        return Err(StartupError::UnsupportedTopology);
    }
    let run_id = info
        .lines()
        .find_map(|line| line.strip_prefix("run_id:"))
        .ok_or(StartupError::InvalidServerIdentity)?
        .trim()
        .to_owned();
    if run_id.len() != 40 || !run_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(StartupError::InvalidServerIdentity);
    }
    // Evicting recovering throttle buckets would manufacture quota.
    if !info
        .lines()
        .any(|line| line.trim() == "maxmemory_policy:noeviction")
    {
        return Err(StartupError::UnsafeEvictionPolicy);
    }
    Ok(run_id)
}

#[cfg(test)]
#[path = "../tests/internal/network.rs"]
mod tests;
