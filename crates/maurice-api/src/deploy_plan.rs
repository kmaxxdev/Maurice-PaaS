//! What a deploy has to do on the host once the image is known.
//!
//! A deploy renders the service's units for the image it would run and compares them
//! byte for byte with what is installed. Identical units, a running unit and a passing
//! health check (when there is one) mean there is nothing to do: no unit is written,
//! nothing restarts, and the container keeps its uptime. The container name carries
//! the image's version (see [`maurice_quadlet::image_version`]), so an unchanged image
//! renders an unchanged unit. A forced rebuild may produce new content under the same
//! tag, so it always restarts. A restart without any change is `marik service restart`.

use crate::services::StoredChange;

/// What the planner saw on the host.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Observed<'a> {
    /// Every rendered unit equals the installed file.
    pub units_identical: bool,
    /// systemd ActiveState of the service's unit.
    pub active_state: &'a str,
    /// The unit has a health check (`Notify=healthy`).
    pub health_checked: bool,
    /// Podman's health status of the running container (`healthy`, `unhealthy`,
    /// `starting`); `None` when it could not be read.
    pub health: Option<&'a str>,
    /// The image is rebuilt under the same tag (`--force-rebuild`).
    pub image_rebuilt: bool,
    /// Why the deploy has to run even when nothing changed: the service is a job (a
    /// finished job is `active (exited)`, which is not "up to date" but "done"), or
    /// the deploy runs job steps first. `None` for an ordinary service.
    pub must_run: Option<&'a str>,
}

/// The runtime step of a deploy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Runtime {
    /// Running, healthy and identical: nothing to do.
    UpToDate,
    /// Not running: start it.
    Start(String),
    /// Running (or settling): restart it.
    Restart(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Decision {
    pub write_units: bool,
    pub runtime: Runtime,
}

impl Decision {
    pub fn is_noop(&self) -> bool {
        !self.write_units && self.runtime == Runtime::UpToDate
    }
}

/// States from which a deploy restarts rather than starts (as `settle` does).
fn running_or_settling(state: &str) -> bool {
    matches!(
        state,
        "active" | "activating" | "reloading" | "deactivating"
    )
}

pub(crate) fn decide(o: &Observed<'_>) -> Decision {
    let run = |why: String| {
        if running_or_settling(o.active_state) {
            Runtime::Restart(why)
        } else {
            Runtime::Start(why)
        }
    };
    if !o.units_identical {
        return Decision {
            write_units: true,
            runtime: run("unit changed".into()),
        };
    }
    let runtime = if o.image_rebuilt {
        run("image rebuilt under the same tag".into())
    } else if let Some(why) = o.must_run {
        run(format!("unit unchanged, but {why}"))
    } else if o.active_state != "active" {
        run(format!("unit unchanged, but it is {}", o.active_state))
    } else if o.health_checked && o.health != Some("healthy") {
        Runtime::Restart(format!(
            "unit unchanged, but its health check reports {}",
            o.health.unwrap_or("nothing")
        ))
    } else {
        Runtime::UpToDate
    };
    Decision {
        write_units: false,
        runtime,
    }
}

/// The lines of a deploy plan: the build decision, then the runtime step. Without a
/// runtime step (the image could not be known: no repository, inputs that do not
/// hash, a unit that does not render) the plan carries only what was decided before
/// the failure; the finding says why, and no `start_unit … ← <image>` line names an
/// image that was never determined.
pub(crate) fn plan_lines(
    build: Vec<StoredChange>,
    runtime: Option<Vec<StoredChange>>,
) -> Vec<StoredChange> {
    let mut lines = build;
    lines.extend(runtime.unwrap_or_default());
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_input_plan_shows_no_runtime_step() {
        let lines = plan_lines(vec![], None);
        assert!(lines.is_empty(), "{lines:?}");
        let start = StoredChange {
            kind: "start_unit".into(),
            target: "dev-api.service ← localhost/acme/shop/api:in-5be0c4d1e8a27f93".into(),
            diff: String::new(),
            destructive: false,
        };
        let lines = plan_lines(vec![], Some(vec![start]));
        assert_eq!(lines.len(), 1);
        assert!(lines[0].target.contains(":in-"));
    }

    fn seen(
        identical: bool,
        state: &'static str,
        health: Option<&'static str>,
    ) -> Observed<'static> {
        Observed {
            units_identical: identical,
            active_state: state,
            health_checked: true,
            health,
            image_rebuilt: false,
            must_run: None,
        }
    }

    #[test]
    fn identical_running_and_healthy_is_a_noop() {
        let d = decide(&seen(true, "active", Some("healthy")));
        assert!(d.is_noop(), "{d:?}");
        // Without a health check, running is enough.
        let d = decide(&Observed {
            health_checked: false,
            ..seen(true, "active", None)
        });
        assert!(d.is_noop(), "{d:?}");
    }

    #[test]
    fn a_changed_unit_is_written_and_restarted() {
        let d = decide(&seen(false, "active", Some("healthy")));
        assert!(d.write_units);
        assert!(matches!(d.runtime, Runtime::Restart(_)), "{d:?}");
        // Not running yet: written and started.
        let d = decide(&seen(false, "inactive", None));
        assert!(d.write_units);
        assert!(matches!(d.runtime, Runtime::Start(_)), "{d:?}");
    }

    #[test]
    fn a_new_image_changes_the_unit_and_restarts() {
        // Another image means another `Image=` and another container name, so the
        // rendered unit differs from the installed one.
        let unit = |image: &str| {
            format!(
                "[Container]\nContainerName=dev-api-{}\nImage={image}\n",
                maurice_quadlet::image_version(image)
            )
        };
        let installed = unit("localhost/acme/shop/api:in-5be0c4d1e8a27f93");
        let same = unit("localhost/acme/shop/api:in-5be0c4d1e8a27f93");
        let next = unit("localhost/acme/shop/api:in-00000000000000aa");
        assert_eq!(installed, same);
        let d = decide(&seen(installed == next, "active", Some("healthy")));
        assert!(d.write_units);
        assert!(matches!(d.runtime, Runtime::Restart(_)));
        // A forced rebuild keeps the tag but not necessarily the content.
        let d = decide(&Observed {
            image_rebuilt: true,
            ..seen(installed == same, "active", Some("healthy"))
        });
        assert!(!d.write_units);
        assert!(matches!(d.runtime, Runtime::Restart(_)), "{d:?}");
    }

    #[test]
    fn identical_but_down_is_started() {
        for state in ["inactive", "failed"] {
            let d = decide(&seen(true, state, None));
            assert!(!d.write_units);
            assert_eq!(
                d.runtime,
                Runtime::Start(format!("unit unchanged, but it is {state}"))
            );
        }
        // Waiting in auto-restart (activating): restarted, as `settle` would.
        let d = decide(&seen(true, "activating", None));
        assert!(matches!(d.runtime, Runtime::Restart(_)), "{d:?}");
    }

    #[test]
    fn identical_but_unhealthy_is_restarted() {
        for h in [Some("unhealthy"), Some("starting"), None] {
            let d = decide(&seen(true, "active", h));
            assert!(!d.write_units);
            assert!(matches!(d.runtime, Runtime::Restart(_)), "{h:?}: {d:?}");
        }
    }

    #[test]
    fn a_job_or_job_steps_are_never_up_to_date() {
        // A finished job is `active (exited)`: identical and "active", yet it runs again.
        for why in ["it is a job: every deploy runs it", "job steps run first"] {
            let d = decide(&Observed {
                health_checked: false,
                must_run: Some(why),
                ..seen(true, "active", None)
            });
            assert!(!d.is_noop(), "{d:?}");
            assert!(!d.write_units);
            assert_eq!(
                d.runtime,
                Runtime::Restart(format!("unit unchanged, but {why}"))
            );
        }
        let d = decide(&Observed {
            must_run: Some("it is a job: every deploy runs it"),
            ..seen(true, "inactive", None)
        });
        assert!(matches!(d.runtime, Runtime::Start(_)), "{d:?}");
    }
}
