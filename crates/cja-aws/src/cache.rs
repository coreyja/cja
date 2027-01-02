//! Holds the current session and decides who renews it. No HTTP here.

use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use jiff::Timestamp;
use tokio::time::Instant;

use crate::{AwsCredentials, Error, sts};

/// STS sessions last 1 hour by default and at least 15 minutes.
const RENEW_BEFORE: Duration = Duration::from_mins(5);
/// Keeps a per-request caller from flooding STS during an outage.
const RETRY_FAILED_RENEWAL_AFTER: Duration = Duration::from_secs(30);

pub(crate) struct Session {
    credentials: Arc<AwsCredentials>,
    deadline: Instant,
}

impl Session {
    /// Samples the monotonic clock first, then the wall clock, so a pause
    /// between the two can only make the deadline earlier.
    pub(crate) fn new(credentials: AwsCredentials) -> Self {
        let now = Instant::now();
        let deadline = now + until(credentials.expires_at);
        Self {
            credentials: Arc::new(credentials),
            deadline,
        }
    }

    /// Zero once expired by either clock. The wall clock catches a clock
    /// corrected forward after minting and time spent suspended; the monotonic
    /// deadline catches a clock set back.
    fn remaining(&self) -> Duration {
        self.deadline
            .saturating_duration_since(Instant::now())
            .min(until(self.credentials.expires_at))
    }

    fn is_valid(&self) -> bool {
        !self.remaining().is_zero()
    }
}

/// Wall-clock time left until `expires_at`; zero if it has passed.
fn until(expires_at: Timestamp) -> Duration {
    Duration::try_from(expires_at.duration_since(Timestamp::now())).unwrap_or(Duration::ZERO)
}

enum Lookup {
    Ready(Arc<AwsCredentials>),
    Renew { seen: u64, valid: bool },
}

struct Failure {
    at: Instant,
    error: Error,
}

#[derive(Default)]
struct State {
    session: Option<Session>,
    /// Finished renewals, successful or not. Lets a waiter tell that another
    /// caller's renewal completed while it waited.
    attempts: u64,
    last_failure: Option<Failure>,
}

impl State {
    fn valid_credentials(&self) -> Option<Arc<AwsCredentials>> {
        self.session
            .as_ref()
            .filter(|session| session.is_valid())
            .map(|session| session.credentials.clone())
    }
}

#[derive(Default)]
pub(crate) struct SessionCache {
    /// Held only for short reads and writes, never across an `.await`.
    state: Mutex<State>,
    /// Held for the whole of a renewal.
    renewal: tokio::sync::Mutex<()>,
}

impl SessionCache {
    /// Returns the cached credentials, running `exchange` only if they are
    /// missing, expired or close to expiry and no other caller is doing so.
    pub(crate) async fn get_or_renew<F, Fut>(
        &self,
        exchange: F,
    ) -> Result<Arc<AwsCredentials>, Error>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Session, Error>>,
    {
        match self.look_up() {
            Lookup::Ready(credentials) => Ok(credentials),
            Lookup::Renew { seen, valid } => self.renew(seen, valid, exchange).await,
        }
    }

    fn look_up(&self) -> Lookup {
        let state = self.state();
        let seen = state.attempts;
        let Some(session) = &state.session else {
            return Lookup::Renew { seen, valid: false };
        };
        let remaining = session.remaining();
        let valid = !remaining.is_zero();
        let failed_recently = state
            .last_failure
            .as_ref()
            .is_some_and(|failure| failure.at.elapsed() < RETRY_FAILED_RENEWAL_AFTER);
        if remaining > RENEW_BEFORE || (valid && failed_recently) {
            Lookup::Ready(session.credentials.clone())
        } else {
            Lookup::Renew { seen, valid }
        }
    }

    async fn renew<F, Fut>(
        &self,
        seen: u64,
        valid: bool,
        exchange: F,
    ) -> Result<Arc<AwsCredentials>, Error>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Session, Error>>,
    {
        let free = if valid {
            self.renewal.try_lock().ok()
        } else {
            None
        };
        let _renewal = if let Some(guard) = free {
            guard
        } else {
            // Someone else is renewing. Don't wait if the session still works;
            // it may have expired since `look_up`.
            if valid && let Some(credentials) = self.state().valid_credentials() {
                return Ok(credentials);
            }
            self.renewal.lock().await
        };

        {
            let state = self.state();
            if state.attempts != seen {
                // Another caller finished a renewal in between; share its result.
                if let Some(credentials) = state.valid_credentials() {
                    return Ok(credentials);
                }
                if let Some(failure) = &state.last_failure {
                    return Err(failure.error.clone());
                }
            }
        }

        let result = exchange().await.and_then(|session| {
            if session.is_valid() {
                Ok(session)
            } else {
                Err(Error::Step {
                    step: sts::STEP,
                    reason: "session is already expired; check the system clock".to_owned(),
                })
            }
        });
        self.finish(result)
    }

    /// Records a finished renewal. Logs only after releasing the state lock.
    fn finish(&self, result: Result<Session, Error>) -> Result<Arc<AwsCredentials>, Error> {
        let mut state = self.state();
        state.attempts += 1;
        match result {
            Ok(session) => {
                let credentials = session.credentials.clone();
                state.session = Some(session);
                state.last_failure = None;
                drop(state);
                tracing::info!(expires_at = %credentials.expires_at, "Renewed AWS credentials");
                Ok(credentials)
            }
            Err(error) => {
                state.last_failure = Some(Failure {
                    at: Instant::now(),
                    error: error.clone(),
                });
                let current = state.valid_credentials();
                drop(state);
                let Some(credentials) = current else {
                    return Err(error);
                };
                tracing::warn!(
                    %error,
                    expires_at = %credentials.expires_at,
                    "AWS credential renewal failed; using the current credentials"
                );
                Ok(credentials)
            }
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("session state lock")
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        future::{Ready, ready},
        task::Poll,
    };

    use futures::{future::join_all, poll};
    use tokio::{sync::Notify, time::advance};
    use zeroize::Zeroizing;

    use super::*;

    const HOUR: Duration = Duration::from_hours(1);

    fn credentials(key: &str, expires_at: Timestamp) -> AwsCredentials {
        AwsCredentials {
            access_key_id: key.to_owned(),
            secret_access_key: Zeroizing::new("canary-secret-key".to_owned()),
            session_token: Zeroizing::new("canary-session-token".to_owned()),
            expires_at,
        }
    }

    fn session(key: &str, ttl: Duration) -> Session {
        Session::new(credentials(key, Timestamp::now() + ttl))
    }

    fn outage() -> Error {
        Error::Step {
            step: sts::STEP,
            reason: "outage".to_owned(),
        }
    }

    /// Counts exchanges. `gated` ones stay open until `release`.
    #[derive(Default)]
    struct Exchanges {
        count: Cell<usize>,
        gate: Notify,
    }

    impl Exchanges {
        fn now(&self, result: Result<Session, Error>) -> Ready<Result<Session, Error>> {
            self.count.set(self.count.get() + 1);
            ready(result)
        }

        async fn gated(
            &self,
            result: impl FnOnce() -> Result<Session, Error>,
        ) -> Result<Session, Error> {
            self.count.set(self.count.get() + 1);
            self.gate.notified().await;
            result()
        }

        fn release(&self) {
            self.gate.notify_one();
        }
    }

    type Outcome = Result<Arc<AwsCredentials>, Error>;

    async fn call(
        cache: &SessionCache,
        exchanges: &Exchanges,
        result: Result<Session, Error>,
    ) -> Outcome {
        cache.get_or_renew(|| exchanges.now(result)).await
    }

    /// A cache holding the one-hour session `old`, minted `age` ago.
    async fn cache_aged(age: Duration) -> SessionCache {
        let cache = SessionCache::default();
        let seeded = call(&cache, &Exchanges::default(), Ok(session("old", HOUR))).await;
        assert_eq!(key(&seeded), "old");
        advance(age).await;
        cache
    }

    /// A cache whose session has expired by the wall clock, while its
    /// monotonic deadline is 30 minutes away.
    fn cache_after_clock_correction() -> SessionCache {
        let cache = SessionCache::default();
        cache.state().session = Some(Session {
            credentials: Arc::new(credentials(
                "old",
                Timestamp::now() - Duration::from_mins(1),
            )),
            deadline: Instant::now() + Duration::from_mins(30),
        });
        cache
    }

    fn key(outcome: &Outcome) -> &str {
        outcome.as_ref().expect("credentials").access_key_id()
    }

    fn ready_key(poll: &Poll<Outcome>) -> &str {
        match poll {
            Poll::Ready(outcome) => key(outcome),
            Poll::Pending => panic!("still waiting"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn first_call_exchanges_and_later_calls_reuse() {
        let cache = SessionCache::default();
        let exchanges = Exchanges::default();
        let first = call(&cache, &exchanges, Ok(session("first", HOUR))).await;
        let second = call(&cache, &exchanges, Ok(session("second", HOUR))).await;
        assert_eq!((key(&first), key(&second)), ("first", "first"));
        assert_eq!(exchanges.count.get(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn renews_inside_the_window_only() {
        let cache = cache_aged(Duration::from_mins(54)).await;
        let exchanges = Exchanges::default();
        let early = call(&cache, &exchanges, Ok(session("new", HOUR))).await;
        assert_eq!((key(&early), exchanges.count.get()), ("old", 0));

        advance(Duration::from_mins(2)).await;
        let late = call(&cache, &exchanges, Ok(session("new", HOUR))).await;
        assert_eq!((key(&late), exchanges.count.get()), ("new", 1));
        let after = call(&cache, &exchanges, Ok(session("newer", HOUR))).await;
        assert_eq!((key(&after), exchanges.count.get()), ("new", 1));
    }

    #[tokio::test(start_paused = true)]
    async fn cold_callers_share_one_exchange() {
        let cache = SessionCache::default();
        let exchanges = Exchanges::default();
        let mut callers: Vec<_> = (0..10)
            .map(|_| Box::pin(cache.get_or_renew(|| exchanges.gated(|| Ok(session("new", HOUR))))))
            .collect();
        for caller in &mut callers {
            assert!(poll!(caller).is_pending());
        }
        exchanges.release();
        for outcome in join_all(callers).await {
            assert_eq!(key(&outcome), "new");
        }
        assert_eq!(exchanges.count.get(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn cold_callers_share_one_failure() {
        let cache = SessionCache::default();
        let exchanges = Exchanges::default();
        let mut callers: Vec<_> = (0..10)
            .map(|_| Box::pin(cache.get_or_renew(|| exchanges.gated(|| Err(outage())))))
            .collect();
        for caller in &mut callers {
            assert!(poll!(caller).is_pending());
        }
        exchanges.release();
        for outcome in join_all(callers).await {
            assert_eq!(outcome.unwrap_err().to_string(), outage().to_string());
        }
        assert_eq!(exchanges.count.get(), 1);

        let next = call(&cache, &exchanges, Ok(session("new", HOUR))).await;
        assert_eq!((key(&next), exchanges.count.get()), ("new", 2));
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_renewing_caller_waits_while_the_session_is_valid() {
        let cache = cache_aged(Duration::from_mins(56)).await;
        let exchanges = Exchanges::default();
        let mut callers: Vec<_> = (0..10)
            .map(|_| Box::pin(cache.get_or_renew(|| exchanges.gated(|| Ok(session("new", HOUR))))))
            .collect();
        let mut leader = callers.remove(0);
        assert!(poll!(&mut leader).is_pending());
        for follower in &mut callers {
            assert_eq!(ready_key(&poll!(follower)), "old");
        }
        exchanges.release();
        assert_eq!(key(&leader.await), "new");
        assert_eq!(exchanges.count.get(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_renewal_keeps_valid_credentials_and_backs_off() {
        let cache = cache_aged(Duration::from_mins(56)).await;
        let exchanges = Exchanges::default();
        let failed = call(&cache, &exchanges, Err(outage())).await;
        assert_eq!((key(&failed), exchanges.count.get()), ("old", 1));

        advance(Duration::from_secs(29)).await;
        let backing_off = call(&cache, &exchanges, Ok(session("new", HOUR))).await;
        assert_eq!((key(&backing_off), exchanges.count.get()), ("old", 1));

        advance(Duration::from_secs(2)).await;
        let retried = call(&cache, &exchanges, Ok(session("new", HOUR))).await;
        assert_eq!((key(&retried), exchanges.count.get()), ("new", 2));
    }

    #[tokio::test(start_paused = true)]
    async fn failure_after_expiry_is_returned_and_retried_at_once() {
        let cache = cache_aged(Duration::from_mins(56)).await;
        advance(Duration::from_mins(5)).await;
        let exchanges = Exchanges::default();
        let failed = call(&cache, &exchanges, Err(outage())).await;
        assert_eq!(failed.unwrap_err().to_string(), outage().to_string());
        let retried = call(&cache, &exchanges, Ok(session("new", HOUR))).await;
        assert_eq!((key(&retried), exchanges.count.get()), ("new", 2));
    }

    #[tokio::test(start_paused = true)]
    async fn session_expiring_during_a_failed_renewal_is_not_returned() {
        let cache = cache_aged(Duration::from_mins(56)).await;
        let exchanges = Exchanges::default();
        let mut caller = Box::pin(cache.get_or_renew(|| exchanges.gated(|| Err(outage()))));
        assert!(poll!(&mut caller).is_pending());
        advance(Duration::from_mins(5)).await;
        exchanges.release();
        assert_eq!(caller.await.unwrap_err().to_string(), outage().to_string());
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_renewal_lets_the_next_caller_renew() {
        let cache = SessionCache::default();
        let exchanges = Exchanges::default();
        let mut cancelled =
            Box::pin(cache.get_or_renew(|| exchanges.gated(|| Ok(session("lost", HOUR)))));
        assert!(poll!(&mut cancelled).is_pending());
        drop(cancelled);
        let next = call(&cache, &exchanges, Ok(session("new", HOUR))).await;
        assert_eq!((key(&next), exchanges.count.get()), ("new", 2));
    }

    #[tokio::test(start_paused = true)]
    async fn wall_clock_expiry_forces_a_renewal() {
        let exchanges = Exchanges::default();
        let cache = cache_after_clock_correction();
        let renewed = call(&cache, &exchanges, Ok(session("new", HOUR))).await;
        assert_eq!((key(&renewed), exchanges.count.get()), ("new", 1));

        let cache = cache_after_clock_correction();
        let failed = call(&cache, &exchanges, Err(outage())).await;
        assert_eq!(failed.unwrap_err().to_string(), outage().to_string());
        assert_eq!(exchanges.count.get(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn callers_wait_when_the_session_expired_by_the_wall_clock() {
        let cache = cache_after_clock_correction();
        let exchanges = Exchanges::default();
        let mut callers: Vec<_> = (0..2)
            .map(|_| Box::pin(cache.get_or_renew(|| exchanges.gated(|| Ok(session("new", HOUR))))))
            .collect();
        for caller in &mut callers {
            assert!(poll!(caller).is_pending());
        }
        exchanges.release();
        for outcome in join_all(callers).await {
            assert_eq!(key(&outcome), "new");
        }
        assert_eq!(exchanges.count.get(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn expiry_between_look_up_and_renew_waits_for_the_renewal() {
        let cache = cache_aged(Duration::from_mins(56)).await;
        let exchanges = Exchanges::default();
        let mut a = Box::pin(cache.get_or_renew(|| exchanges.gated(|| Ok(session("new", HOUR)))));
        assert!(poll!(&mut a).is_pending());

        let Lookup::Renew { seen, valid: true } = cache.look_up() else {
            panic!("expected a renewal with a valid session");
        };
        advance(Duration::from_mins(5)).await;
        let mut b = Box::pin(cache.renew(seen, true, || exchanges.now(Err(outage()))));
        assert!(poll!(&mut b).is_pending());

        exchanges.release();
        assert_eq!(key(&a.await), "new");
        assert_eq!(key(&b.await), "new");
        assert_eq!(exchanges.count.get(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn already_expired_session_is_a_failed_renewal() {
        let exchanges = Exchanges::default();
        let cold = SessionCache::default();
        let error = call(&cold, &exchanges, Ok(session("expired", Duration::ZERO)))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "AWS AssumeRoleWithWebIdentity failed: session is already expired; check the system clock"
        );

        let exchanges = Exchanges::default();
        let cache = cache_aged(Duration::from_mins(56)).await;
        let kept = call(&cache, &exchanges, Ok(session("expired", Duration::ZERO))).await;
        assert_eq!((key(&kept), exchanges.count.get()), ("old", 1));
        let backing_off = call(&cache, &exchanges, Ok(session("new", HOUR))).await;
        assert_eq!((key(&backing_off), exchanges.count.get()), ("old", 1));
    }
}
