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
    /// Consecutive `failed`/`inactive` readings that count as down for good; longer
    /// than systemd's restart delay so a unit between two attempts is not judged.
    pub dead_polls: u32,
}

impl SettleConfig {
    /// For a unit whose health check becomes healthy or unhealthy within
    /// `health_secs` (see `HealthTiming::worst_case_secs`); one more start cycle plus
    /// slack, at least a minute, at most ten.
    pub fn for_health(health_secs: Option<u64>) -> Self {
        let secs = health_secs.map_or(60, |s| s + 30).clamp(60, 600);
        SettleConfig {
            timeout: Duration::from_secs(secs),
            poll: Duration::from_secs(1),
            stable_polls: 2,
            dead_polls: 5,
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

    let deadline = tokio::time::Instant::now() + cfg.timeout;
    let (mut up, mut down) = (0u32, 0u32);
    loop {
        let st = agent.unit_status(user, unit).await?;
        match st.active_state.as_str() {
            "active" => {
                up += 1;
                down = 0;
            }
            "failed" | "inactive" => {
                down += 1;
                up = 0;
            }
            _ => {
                up = 0;
                down = 0;
            }
        }
        let done = if up >= cfg.stable_polls {
            Some(true)
        } else if down >= cfg.dead_polls || tokio::time::Instant::now() >= deadline {
            Some(false)
        } else {
            None
        };
        if let Some(healthy) = done {
            return Ok(Outcome {
                healthy,
                status: st,
                job_error,
                restarted,
            });
        }
        tokio::time::sleep(cfg.poll).await;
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
        states: Mutex<VecDeque<(&'static str, &'static str)>>,
        last: Mutex<(&'static str, &'static str)>,
        job_fails: bool,
        calls: Mutex<Vec<String>>,
    }

    impl Scripted {
        fn new(job_fails: bool, states: &[(&'static str, &'static str)]) -> Self {
            Scripted {
                states: Mutex::new(states.iter().copied().collect()),
                last: Mutex::new(("inactive", "dead")),
                job_fails,
                calls: Mutex::new(vec![]),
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
            unimplemented!()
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
            dead_polls: 5,
        }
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

    #[test]
    fn timeout_follows_the_health_check() {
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
