//! Start a unit for a deployment and judge the result once systemd has settled.
//!
//! The outcome of a `systemctl start` job is not the state of the service. A unit
//! that was failed or waiting in `auto-restart` before the deploy can have its start
//! job fail (it joins the pending restart, which runs into the old failure) while
//! `Restart=on-failure` brings it up moments later; systemd 254+ also passes through
//! a transient `failed` state between restarts. So the deploy clears the failed state
//! first, restarts instead of starting when a restart is pending, and then watches
//! the unit until it is steadily active or has stayed down, within a bounded time.

use maurice_agent::{Agent, AgentError, UnitStatus, UserRef};
use std::time::Duration;

#[derive(Debug, Clone, Copy)]
pub struct SettleConfig {
    /// How long to wait after the start job for the unit to come up.
    pub timeout: Duration,
    pub poll: Duration,
    /// Consecutive `active` readings that count as up.
    pub stable_polls: u32,
    /// How long the unit must stay `active` without an automatic restart before it
    /// counts as up. With `Notify=healthy` systemd reports `active` only after a
    /// passing health check, so zero is enough; without a health check `active` only
    /// means the process started, and a container that crashes a few seconds later
    /// would otherwise be recorded healthy.
    pub min_uptime: Duration,
    /// Consecutive `failed`/`inactive` readings that count as down for good; longer
    /// than systemd's restart delay so a unit between two attempts is not judged.
    pub dead_polls: u32,
    /// Automatic restarts (systemd `NRestarts`) during the wait that mean a crash loop.
    pub max_restarts: u32,
}

impl SettleConfig {
    /// Stability window for a unit without a health check.
    pub const UPTIME_WITHOUT_HEALTH: Duration = Duration::from_secs(10);

    /// For a unit whose health check becomes healthy or unhealthy within
    /// `health_secs` (see `HealthTiming::worst_case_secs`); one more start cycle plus
    /// slack, at least a minute, at most ten. `None`: the unit has no health check and
    /// must stay up for [`Self::UPTIME_WITHOUT_HEALTH`].
    pub fn for_health(health_secs: Option<u64>) -> Self {
        let secs = health_secs.map_or(60, |s| s + 30).clamp(60, 600);
        SettleConfig {
            timeout: Duration::from_secs(secs),
            poll: Duration::from_secs(1),
            stable_polls: 2,
            min_uptime: if health_secs.is_some() {
                Duration::ZERO
            } else {
                Self::UPTIME_WITHOUT_HEALTH
            },
            dead_polls: 5,
            max_restarts: 3,
        }
    }

    /// Whether `active` already means healthy (`Notify=healthy`).
    pub fn health_checked(&self) -> bool {
        self.min_uptime.is_zero()
    }

    /// What the deploy log says the start waits for.
    pub fn waits_for(&self) -> String {
        if self.health_checked() {
            "waits for healthy".into()
        } else {
            format!(
                "no health check; waits until it stays up for {}s",
                self.min_uptime.as_secs()
            )
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub healthy: bool,
    /// Last state read from systemd.
    pub status: UnitStatus,
    /// Error of the start (or restart) job, if it failed; kept for the apply log even
    /// when the unit came up afterwards.
    pub job_error: Option<String>,
    /// Whether the job was a restart.
    pub restarted: bool,
    /// Time from the end of the start job to the verdict.
    pub waited: Duration,
    /// Why the unit was judged failed (`None` when healthy).
    pub reason: Option<String>,
}

/// States from which `restart` is the right job: running, starting, or waiting in
/// `auto-restart` (a plain `start` would wait for the holdoff and inherit its result).
fn wants_restart(st: &UnitStatus) -> bool {
    matches!(
        st.active_state.as_str(),
        "active" | "activating" | "reloading" | "deactivating"
    )
}

pub async fn start_and_settle(
    agent: &dyn Agent,
    user: &UserRef,
    unit: &str,
    cfg: SettleConfig,
) -> Result<Outcome, AgentError> {
    let before = agent.unit_status(user, unit).await?;
    // Clears `failed` and the start rate limit; harmless for a healthy unit. A unit
    // that systemd does not know yet refuses, which the start below reports better.
    if let Err(e) = agent.reset_failed(user, unit).await {
        tracing::debug!(unit, error = %e, "reset-failed");
    }
    let restarted = wants_restart(&before);
    let job = if restarted {
        agent.restart_unit(user, unit).await
    } else {
        agent.start_unit(user, unit).await
    };
    let job_error = match job {
        Ok(()) => None,
        // The unit cannot be addressed at all: nothing to wait for.
        Err(e @ (AgentError::Refused(_) | AgentError::NoSuchUser(_))) => return Err(e),
        Err(e) => Some(e.to_string()),
    };

    let t0 = tokio::time::Instant::now();
    let deadline = t0 + cfg.timeout;
    let (mut up, mut down) = (0u32, 0u32);
    // When the current `active` stretch began; a restart in between starts it anew.
    let mut up_since: Option<tokio::time::Instant> = None;
    let mut last_restarts: Option<u32> = None;
    let mut restarts = 0u32;
    loop {
        let st = agent.unit_status(user, unit).await?;
        let now = tokio::time::Instant::now();
        // Count increases only: a manual restart resets the counter.
        let mut restarted_now = false;
        if let (Some(prev), Some(n)) = (last_restarts, st.n_restarts)
            && n > prev
        {
            restarts += n - prev;
            restarted_now = true;
        }
        if st.n_restarts.is_some() {
            last_restarts = st.n_restarts;
        }
        match st.active_state.as_str() {
            "active" if !restarted_now => {
                up += 1;
                down = 0;
                up_since.get_or_insert(now);
            }
            "active" => {
                up = 1;
                down = 0;
                up_since = Some(now);
            }
            "failed" | "inactive" => {
                down += 1;
                up = 0;
                up_since = None;
            }
            _ => {
                up = 0;
                down = 0;
                up_since = None;
            }
        }
        let steady = up >= cfg.stable_polls && up_since.is_some_and(|t| now - t >= cfg.min_uptime);
        let waited_secs = (now - t0).as_secs();
        let verdict = if steady {
            Some(None)
        } else if down >= cfg.dead_polls {
            Some(Some(format!("stayed down after {waited_secs}s")))
        } else if restarts >= cfg.max_restarts {
            Some(Some(format!(
                "restarted {restarts} times in {waited_secs}s (crash loop)"
            )))
        } else if now >= deadline {
            Some(Some(if cfg.health_checked() {
                format!("not healthy after waiting {waited_secs}s")
            } else {
                format!(
                    "did not stay up for {}s within {waited_secs}s",
                    cfg.min_uptime.as_secs()
                )
            }))
        } else {
            None
        };
        if let Some(reason) = verdict {
            return Ok(Outcome {
                healthy: reason.is_none(),
                status: st,
                job_error,
                restarted,
                waited: now - t0,
                reason,
            });
        }
        tokio::time::sleep(cfg.poll).await;
    }
}

/// How a job's run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobOutcome {
    /// Exited 0.
    pub succeeded: bool,
    pub status: UnitStatus,
    /// Error of the start job (a failed oneshot fails its job), kept for the log.
    pub job_error: Option<String>,
    /// Why the run counts as failed (`None` when it succeeded).
    pub reason: Option<String>,
}

/// A job unit (`Type=oneshot`, `RemainAfterExit=yes`) after its start job: `Some(true)`
/// once it exited 0, `Some(false)` once it failed, `None` while it still runs.
/// `inactive` is what a successful oneshot without `RemainAfterExit=` settles in, so it
/// counts as success unless the start job itself failed.
pub fn job_verdict(st: &UnitStatus, job_failed: bool) -> Option<bool> {
    match (st.active_state.as_str(), st.sub_state.as_str()) {
        ("active", "exited") => Some(true),
        ("failed", _) => Some(false),
        ("inactive", _) => Some(!job_failed),
        _ => None,
    }
}

/// Run a job unit once and wait for its exit. `restart` re-runs a oneshot that a
/// previous run left `active (exited)`, where `start` would do nothing; the job
/// returns when the container has exited. A run that outlives `timeout` (systemd's
/// own `TimeoutStartSec=` normally ends it first) is reported as failed.
pub async fn run_job(
    agent: &dyn Agent,
    user: &UserRef,
    unit: &str,
    timeout: Duration,
    poll: Duration,
) -> Result<JobOutcome, AgentError> {
    if let Err(e) = agent.reset_failed(user, unit).await {
        tracing::debug!(unit, error = %e, "reset-failed");
    }
    let t0 = tokio::time::Instant::now();
    let job_error = match agent.restart_unit(user, unit).await {
        Ok(()) => None,
        Err(e @ (AgentError::Refused(_) | AgentError::NoSuchUser(_))) => return Err(e),
        Err(e) => Some(e.to_string()),
    };
    loop {
        let st = agent.unit_status(user, unit).await?;
        if let Some(ok) = job_verdict(&st, job_error.is_some()) {
            let reason = (!ok).then(|| match &job_error {
                Some(e) => format!("the job failed: {e}"),
                None => format!("the job ended {} ({})", st.active_state, st.sub_state),
            });
            return Ok(JobOutcome {
                succeeded: ok,
                status: st,
                job_error,
                reason,
            });
        }
        if tokio::time::Instant::now() - t0 >= timeout {
            return Ok(JobOutcome {
                succeeded: false,
                reason: Some(format!(
                    "still {} ({}) after {}s",
                    st.active_state,
                    st.sub_state,
                    timeout.as_secs()
                )),
                status: st,
                job_error,
            });
        }
        tokio::time::sleep(poll).await;
    }
}

/// Wait until a dependency satisfies `condition` (`started` or `healthy`), at most
/// `timeout`. Fails at once when waiting cannot help (the unit is down, or its health
/// check reports unhealthy), with the reason.
pub async fn wait_ready(
    agent: &dyn Agent,
    user: &UserRef,
    unit: &str,
    stem: &str,
    condition: maurice_core::DependencyCondition,
    timeout: Duration,
    poll: Duration,
) -> Result<Result<(), String>, AgentError> {
    use maurice_core::deps::{Observed, Readiness, readiness};
    let t0 = tokio::time::Instant::now();
    loop {
        let st = agent.unit_status(user, unit).await?;
        let health = if condition == maurice_core::DependencyCondition::Healthy
            && st.active_state == "active"
        {
            agent.container_health(user, stem).await.unwrap_or_default()
        } else {
            None
        };
        let r = readiness(
            condition,
            &Observed {
                active_state: &st.active_state,
                sub_state: &st.sub_state,
                health: health.as_deref(),
            },
        );
        match r {
            Readiness::Ready => return Ok(Ok(())),
            Readiness::NotReady(why) => return Ok(Err(why)),
            Readiness::Pending(why) if tokio::time::Instant::now() - t0 >= timeout => {
                return Ok(Err(format!("{why} after {}s", timeout.as_secs())));
            }
            Readiness::Pending(_) => tokio::time::sleep(poll).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use maurice_agent::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// Plays back unit states and records the jobs it was asked for.
    struct Scripted {
        states: Mutex<VecDeque<(&'static str, &'static str, u32)>>,
        last: Mutex<(&'static str, &'static str, u32)>,
        job_fails: bool,
        calls: Mutex<Vec<String>>,
        /// Health readings, the last one repeating.
        health: Mutex<VecDeque<&'static str>>,
    }

    impl Scripted {
        fn new(job_fails: bool, states: &[(&'static str, &'static str)]) -> Self {
            let states: Vec<_> = states.iter().map(|&(a, s)| (a, s, 0)).collect();
            Self::with_restarts(job_fails, &states)
        }
        fn with_restarts(job_fails: bool, states: &[(&'static str, &'static str, u32)]) -> Self {
            Scripted {
                states: Mutex::new(states.iter().copied().collect()),
                last: Mutex::new(("inactive", "dead", 0)),
                job_fails,
                calls: Mutex::new(vec![]),
                health: Mutex::new(VecDeque::new()),
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
        fn job(&self, name: &str) -> maurice_agent::Result<()> {
            self.calls.lock().unwrap().push(name.into());
            if self.job_fails {
                Err(AgentError::Host(format!(
                    "systemctl {name}: Job for x.service failed"
                )))
            } else {
                Ok(())
            }
        }
    }

    #[async_trait]
    impl Agent for Scripted {
        async fn unit_status(&self, _: &UserRef, unit: &str) -> maurice_agent::Result<UnitStatus> {
            let mut q = self.states.lock().unwrap();
            let mut last = self.last.lock().unwrap();
            if let Some(s) = q.pop_front() {
                *last = s;
            }
            Ok(UnitStatus {
                unit: unit.into(),
                active_state: last.0.into(),
                sub_state: last.1.into(),
                since_unix: None,
                n_restarts: Some(last.2),
            })
        }
        async fn reset_failed(&self, _: &UserRef, _: &str) -> maurice_agent::Result<()> {
            self.calls.lock().unwrap().push("reset-failed".into());
            Ok(())
        }
        async fn start_unit(&self, _: &UserRef, _: &str) -> maurice_agent::Result<()> {
            self.job("start")
        }
        async fn restart_unit(&self, _: &UserRef, _: &str) -> maurice_agent::Result<()> {
            self.job("restart")
        }
        async fn stop_unit(&self, _: &UserRef, _: &str) -> maurice_agent::Result<()> {
            unimplemented!()
        }
        async fn create_user(&self, _: &NewUser) -> maurice_agent::Result<UserRef> {
            unimplemented!()
        }
        async fn delete_user(&self, _: &UserRef, _: bool) -> maurice_agent::Result<()> {
            unimplemented!()
        }
        async fn write_unit(&self, _: &UserRef, _: &str, _: &str) -> maurice_agent::Result<()> {
            unimplemented!()
        }
        async fn remove_unit(&self, _: &UserRef, _: &str) -> maurice_agent::Result<()> {
            unimplemented!()
        }
        async fn read_unit(&self, _: &UserRef, _: &str) -> maurice_agent::Result<Option<String>> {
            unimplemented!()
        }
        async fn daemon_reload(&self, _: &UserRef) -> maurice_agent::Result<()> {
            unimplemented!()
        }
        async fn set_secret(&self, _: &UserRef, _: &str, _: &[u8]) -> maurice_agent::Result<()> {
            unimplemented!()
        }
        async fn read_journal(
            &self,
            _: &UserRef,
            _: &str,
            _: u32,
            _: Option<u64>,
            _: Option<&str>,
        ) -> maurice_agent::Result<Vec<JournalLine>> {
            unimplemented!()
        }
        async fn container_stats(
            &self,
            _: &UserRef,
            _: &str,
        ) -> maurice_agent::Result<Option<ContainerStats>> {
            unimplemented!()
        }
        async fn container_health(
            &self,
            _: &UserRef,
            _: &str,
        ) -> maurice_agent::Result<Option<String>> {
            let mut q = self.health.lock().unwrap();
            let h = if q.len() > 1 {
                q.pop_front()
            } else {
                q.front().copied()
            };
            Ok(h.map(str::to_string))
        }
        async fn build_image(
            &self,
            _: &UserRef,
            _: &BuildSpec,
        ) -> maurice_agent::Result<BuildResult> {
            unimplemented!()
        }
        async fn write_user_file(
            &self,
            _: &UserRef,
            _: &str,
            _: &str,
        ) -> maurice_agent::Result<()> {
            unimplemented!()
        }
        async fn read_user_file(
            &self,
            _: &UserRef,
            _: &str,
        ) -> maurice_agent::Result<Option<String>> {
            unimplemented!()
        }
        async fn exec_in_service(
            &self,
            _: &UserRef,
            _: &str,
            _: &[String],
            _: &[u8],
            _: std::time::Duration,
        ) -> maurice_agent::Result<maurice_agent::ExecOutput> {
            unimplemented!()
        }
        async fn podman_exec(
            &self,
            _: &UserRef,
            _: &str,
            _: &[&str],
        ) -> maurice_agent::Result<String> {
            unimplemented!()
        }
        async fn write_host_file(&self, _: &str, _: &str) -> maurice_agent::Result<()> {
            unimplemented!()
        }
        async fn read_host_file(&self, _: &str) -> maurice_agent::Result<Option<String>> {
            unimplemented!()
        }
        async fn podman_exec_root(&self, _: &str, _: &[&str]) -> maurice_agent::Result<String> {
            unimplemented!()
        }
        async fn spawn_in_service(
            &self,
            _: &UserRef,
            _: &str,
            _: &[String],
            _: std::time::Duration,
        ) -> maurice_agent::Result<maurice_agent::StreamingProcess> {
            unimplemented!()
        }
        async fn spawn_helper(
            &self,
            _: &UserRef,
            _: &maurice_agent::HelperRun,
            _: std::time::Duration,
        ) -> maurice_agent::Result<maurice_agent::StreamingProcess> {
            unimplemented!()
        }
        async fn start_scratch(
            &self,
            _: &UserRef,
            _: &maurice_agent::ScratchSpec,
        ) -> maurice_agent::Result<()> {
            unimplemented!()
        }
        async fn remove_scratch(&self, _: &UserRef, _: &str) -> maurice_agent::Result<()> {
            unimplemented!()
        }
        async fn write_user_systemd_unit(
            &self,
            _: &UserRef,
            _: &str,
            _: &str,
        ) -> maurice_agent::Result<()> {
            unimplemented!()
        }
        async fn remove_user_systemd_unit(
            &self,
            _: &UserRef,
            _: &str,
        ) -> maurice_agent::Result<()> {
            unimplemented!()
        }
        async fn read_user_systemd_unit(
            &self,
            _: &UserRef,
            _: &str,
        ) -> maurice_agent::Result<Option<String>> {
            unimplemented!()
        }
        async fn enable_timer(&self, _: &UserRef, _: &str) -> maurice_agent::Result<()> {
            unimplemented!()
        }
        async fn disable_timer(&self, _: &UserRef, _: &str) -> maurice_agent::Result<()> {
            unimplemented!()
        }
    }

    fn user() -> UserRef {
        UserRef {
            name: "ws-shop".into(),
            uid: 60001,
        }
    }

    fn fast() -> SettleConfig {
        SettleConfig {
            timeout: Duration::from_millis(200),
            poll: Duration::from_millis(1),
            stable_polls: 2,
            min_uptime: Duration::ZERO,
            dead_polls: 5,
            max_restarts: 3,
        }
    }

    /// Without a health check: the unit must stay up for `min_uptime`.
    fn no_health() -> SettleConfig {
        SettleConfig {
            timeout: Duration::from_secs(5),
            min_uptime: Duration::from_millis(30),
            ..fast()
        }
    }

    /// The VM finding: a container without a health check that crashes a few seconds
    /// after starting was recorded healthy after two `active` readings.
    #[tokio::test]
    async fn unit_without_health_check_that_crashes_soon_is_failed() {
        let a = Scripted::with_restarts(
            false,
            &[
                ("inactive", "dead", 0),
                ("active", "running", 0),
                ("active", "running", 0),
                ("active", "running", 0),
                ("activating", "auto-restart", 1),
                ("active", "running", 1),
                ("active", "running", 1),
                ("activating", "auto-restart", 2),
                ("active", "running", 2),
                ("active", "running", 3),
                ("active", "running", 3),
            ],
        );
        let out = start_and_settle(&a, &user(), "dev-api.service", no_health())
            .await
            .unwrap();
        assert!(!out.healthy, "{out:?}");
        assert!(
            out.reason.as_deref().unwrap().contains("crash loop"),
            "{out:?}"
        );
    }

    #[tokio::test]
    async fn unit_without_health_check_that_stays_up_is_healthy() {
        let a = Scripted::new(false, &[("inactive", "dead"), ("active", "running")]);
        let cfg = no_health();
        let out = start_and_settle(&a, &user(), "dev-api.service", cfg)
            .await
            .unwrap();
        assert!(out.healthy, "{out:?}");
        assert!(out.waited >= cfg.min_uptime);
    }

    #[tokio::test]
    async fn restart_between_two_readings_restarts_the_window() {
        // Always `active` when polled, but the restart counter moves: not stable.
        let mut states = vec![("inactive", "dead", 0)];
        for n in 0..4 {
            states.push(("active", "running", n));
        }
        let a = Scripted::with_restarts(false, &states);
        let out = start_and_settle(&a, &user(), "dev-api.service", no_health())
            .await
            .unwrap();
        assert!(!out.healthy, "{out:?}");
    }

    /// The reported race: the unit sits in auto-restart before the deploy, the start
    /// job fails, systemd passes through `failed` and brings the unit up. The old code
    /// read the state once right after the job and recorded a failed deployment.
    #[tokio::test]
    async fn self_healing_unit_is_recorded_healthy() {
        let a = Scripted::new(
            true,
            &[
                ("activating", "auto-restart"), // before
                ("failed", "failed"),           // right after the job: what the old code saw
                ("activating", "auto-restart"),
                ("activating", "start"),
                ("active", "running"),
            ],
        );
        let out = start_and_settle(&a, &user(), "dev-api.service", fast())
            .await
            .unwrap();
        assert!(out.healthy, "{out:?}");
        assert!(out.job_error.is_some(), "the job error is kept for the log");
        assert!(out.restarted, "auto-restart is restarted, not started");
        assert_eq!(a.calls(), ["reset-failed", "restart"]);
        assert_eq!(out.status.active_state, "active");
    }

    #[tokio::test]
    async fn failed_unit_is_reset_and_started() {
        let a = Scripted::new(false, &[("failed", "failed"), ("active", "running")]);
        let out = start_and_settle(&a, &user(), "dev-api.service", fast())
            .await
            .unwrap();
        assert!(out.healthy);
        assert!(!out.restarted);
        assert_eq!(a.calls(), ["reset-failed", "start"]);
    }

    #[tokio::test]
    async fn unit_that_stays_down_fails_without_waiting_for_the_timeout() {
        let a = Scripted::new(true, &[("inactive", "dead"), ("failed", "failed")]);
        let cfg = SettleConfig {
            timeout: Duration::from_secs(30),
            ..fast()
        };
        let t0 = std::time::Instant::now();
        let out = start_and_settle(&a, &user(), "dev-api.service", cfg)
            .await
            .unwrap();
        assert!(!out.healthy);
        assert_eq!(out.status.active_state, "failed");
        assert!(t0.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn unit_flapping_or_stuck_starting_fails_at_the_timeout() {
        // Up for one reading, then crash-looping: never steadily active.
        let mut states = vec![("inactive", "dead"), ("active", "running")];
        for _ in 0..1000 {
            states.push(("activating", "auto-restart"));
            states.push(("active", "running"));
        }
        let a = Scripted::new(false, &states);
        let out = start_and_settle(&a, &user(), "dev-api.service", fast())
            .await
            .unwrap();
        assert!(!out.healthy, "{out:?}");
    }

    #[tokio::test]
    async fn transient_failed_between_restarts_is_not_final() {
        let a = Scripted::new(
            false,
            &[
                ("active", "running"), // before: a redeploy
                ("failed", "failed"),
                ("failed", "failed"),
                ("activating", "auto-restart"),
                ("active", "running"),
            ],
        );
        let out = start_and_settle(&a, &user(), "dev-api.service", fast())
            .await
            .unwrap();
        assert!(out.healthy);
        assert_eq!(a.calls(), ["reset-failed", "restart"]);
    }

    #[tokio::test]
    async fn job_that_exits_zero_succeeds_and_is_rerun_with_restart() {
        // Left `active (exited)` by its previous run: `restart` runs it again.
        let a = Scripted::new(false, &[("active", "exited")]);
        let ms = Duration::from_millis(1);
        let out = run_job(
            &a,
            &user(),
            "dev-migrate.service",
            Duration::from_secs(1),
            ms,
        )
        .await
        .unwrap();
        assert!(out.succeeded, "{out:?}");
        assert_eq!(a.calls(), ["reset-failed", "restart"]);
    }

    #[tokio::test]
    async fn job_that_exits_non_zero_fails() {
        let a = Scripted::new(true, &[("failed", "failed")]);
        let ms = Duration::from_millis(1);
        let out = run_job(
            &a,
            &user(),
            "dev-migrate.service",
            Duration::from_secs(1),
            ms,
        )
        .await
        .unwrap();
        assert!(!out.succeeded);
        assert!(out.reason.unwrap().contains("the job failed"));
    }

    #[tokio::test]
    async fn job_still_running_at_the_deadline_fails() {
        let a = Scripted::new(false, &[("activating", "start")]);
        let ms = Duration::from_millis(1);
        let out = run_job(
            &a,
            &user(),
            "dev-migrate.service",
            Duration::from_millis(20),
            ms,
        )
        .await
        .unwrap();
        assert!(!out.succeeded);
        assert!(out.reason.unwrap().starts_with("still activating"));
    }

    #[test]
    fn job_verdicts() {
        let st = |a: &str, s: &str| UnitStatus {
            unit: "j".into(),
            active_state: a.into(),
            sub_state: s.into(),
            since_unix: None,
            n_restarts: None,
        };
        assert_eq!(job_verdict(&st("active", "exited"), false), Some(true));
        assert_eq!(job_verdict(&st("failed", "failed"), true), Some(false));
        assert_eq!(job_verdict(&st("inactive", "dead"), false), Some(true));
        assert_eq!(job_verdict(&st("inactive", "dead"), true), Some(false));
        assert_eq!(job_verdict(&st("activating", "start"), false), None);
        // A container that keeps running is not done: Quadlet did not make it a oneshot.
        assert_eq!(job_verdict(&st("active", "running"), false), None);
    }

    #[tokio::test]
    async fn waits_for_a_dependency_to_turn_healthy() {
        use maurice_core::DependencyCondition::{Healthy, Started};
        let ms = Duration::from_millis(1);
        let a = Scripted::new(false, &[("activating", "start"), ("active", "running")]);
        *a.health.lock().unwrap() = ["starting", "starting", "healthy"].into();
        let r = wait_ready(
            &a,
            &user(),
            "dev-db.service",
            "dev-db",
            Healthy,
            Duration::from_secs(1),
            ms,
        )
        .await
        .unwrap();
        assert_eq!(r, Ok(()));
        // Down: no point in waiting.
        let a = Scripted::new(false, &[("failed", "failed")]);
        let r = wait_ready(
            &a,
            &user(),
            "dev-db.service",
            "dev-db",
            Started,
            Duration::from_secs(30),
            ms,
        )
        .await
        .unwrap();
        assert_eq!(r, Err("it is failed (failed)".into()));
        // Never healthy within the time.
        let a = Scripted::new(false, &[("active", "running")]);
        *a.health.lock().unwrap() = ["starting"].into();
        let r = wait_ready(
            &a,
            &user(),
            "dev-db.service",
            "dev-db",
            Healthy,
            Duration::from_millis(20),
            ms,
        )
        .await
        .unwrap();
        assert!(r.unwrap_err().ends_with("after 0s"));
    }

    #[test]
    fn timeout_follows_the_health_check() {
        assert!(SettleConfig::for_health(Some(30)).health_checked());
        assert!(!SettleConfig::for_health(None).health_checked());
        assert_eq!(
            SettleConfig::for_health(None).min_uptime,
            SettleConfig::UPTIME_WITHOUT_HEALTH
        );
        assert_eq!(
            SettleConfig::for_health(None).timeout,
            Duration::from_secs(60)
        );
        assert_eq!(
            SettleConfig::for_health(Some(175)).timeout,
            Duration::from_secs(205)
        );
        assert_eq!(
            SettleConfig::for_health(Some(5000)).timeout,
            Duration::from_secs(600)
        );
    }
}
