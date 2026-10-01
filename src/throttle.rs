use crate::*;
use std::{num::NonZeroUsize, time::Duration};

/// cthl's distributed Store over the same supplied Valkey connection and scope.
/// Rate state is separate from application records and cannot be deleted through
/// generation operations. Retention is bounded by the scoped maximum TTL.
/// Keys must be opaque keyed hashes supplied by the quota owner. Never pass an
/// address, raw IP, member pseudonym, or another reversible identity here.
pub struct ThrottleStore<N, C> {
    store: Arc<Valkey<N, C>>,
    capacity: usize,
}
impl<N: Network, C: Clock> ThrottleStore<N, C> {
    pub fn new(store: Arc<Valkey<N, C>>, capacity: NonZeroUsize) -> Result<Self, Error> {
        if capacity.get() > 1_000_000 {
            return Err(Error::Invalid);
        }
        Ok(Self {
            store,
            capacity: capacity.get(),
        })
    }
}
impl<N, C> fmt::Debug for ThrottleStore<N, C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ThrottleStore([REDACTED])")
    }
}
impl<N: Network, C: Clock> cthl::Store for ThrottleStore<N, C> {
    async fn check(&self, request: cthl::Request<'_>) -> Result<cthl::Decision, cthl::StoreError> {
        use cthl::{Decision, StoreError};
        if request.namespace() != self.store.scope.community() {
            return Err(StoreError::Unavailable);
        }
        let interval = request.limit().replenish_interval();
        let full = interval * request.limit().burst();
        if full.as_millis() >= u128::from(self.store.limits.ttl_ms) {
            return Err(StoreError::ClockOverflow);
        }
        let tolerance = interval * (request.limit().burst() - 1);
        let pair = |d: Duration| json!([d.as_secs(), d.subsec_nanos()]);
        let reply = self
            .store
            .execute(
                THROTTLE,
                json!({
                    "key":format!("{}:{}",hex(request.action().as_bytes()),hex(request.key())),
                    "interval":pair(interval),"full":pair(full),"tolerance":pair(tolerance),
                    "burst":request.limit().burst(),"capacity":self.capacity,
                }),
            )
            .await
            .map_err(|error| match error {
                Error::Capacity => StoreError::CapacityExhausted,
                Error::Conflict => StoreError::PolicyConflict,
                Error::ClockRegression => StoreError::ClockWentBackwards,
                _ => StoreError::Unavailable,
            })?;
        match reply.decision.as_str() {
            "allowed" => Ok(Decision::Allowed),
            "denied" => Ok(Decision::Denied {
                retry_after: Duration::new(reply.seconds, reply.nanos),
            }),
            _ => Err(StoreError::Unavailable),
        }
    }
}
