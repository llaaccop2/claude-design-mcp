//! The step a bounded tool call is in, so its overall time limit can say where it was stuck.
//!
//! [`bounded`] runs a call with a time limit and a fresh step marker; code under it names its
//! current step with [`enter`] (a no-op outside a bounded call) and reads it back with [`current`].

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow};

tokio::task_local! {
    static STEP: Arc<Mutex<String>>;
}

/// Record the step the current [`bounded`] call is in.
pub fn enter(step: impl Into<String>) {
    let step = step.into();
    let _ = STEP.try_with(|current| *current.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = step);
}

/// The current step, or `None` outside a [`bounded`] call.
pub fn current() -> Option<String> {
    STEP.try_with(|current| current.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()).ok()
}

/// `90s`, or `1500ms` when the limit is not whole seconds.
pub fn duration_text(limit: Duration) -> String {
    if limit.subsec_millis() == 0 { format!("{}s", limit.as_secs()) } else { format!("{}ms", limit.as_millis()) }
}

fn timed_out(tool: &str, limit: Duration, step: &str) -> anyhow::Error {
    anyhow!("{tool} timed out after {} while {step}", duration_text(limit))
}

/// Run `work` within `limit`; on expiry fail with `<tool> timed out after <limit> while <step>`.
pub async fn bounded<T>(tool: &str, limit: Duration, work: impl Future<Output = Result<T>>) -> Result<T> {
    let step = Arc::new(Mutex::new("starting".to_string()));
    match tokio::time::timeout(limit, STEP.scope(step.clone(), work)).await {
        Ok(result) => result,
        Err(_) => Err(timed_out(tool, limit, &step.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn names_the_step_a_call_was_stuck_in() {
        let error = bounded("design_measure", Duration::from_millis(50), async {
            enter("starting the browser session");
            enter("waiting for network idle on Main.dc.html");
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(())
        })
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "design_measure timed out after 50ms while waiting for network idle on Main.dc.html");
    }

    #[tokio::test]
    async fn passes_results_through_and_scopes_steps() {
        let value = bounded("x", Duration::from_secs(5), async {
            enter("measuring");
            Ok(current())
        })
        .await
        .unwrap();
        assert_eq!(value.as_deref(), Some("measuring"));
        assert_eq!(bounded::<()>("x", Duration::from_secs(5), async { anyhow::bail!("bad board") }).await.unwrap_err().to_string(), "bad board");
        enter("ignored");
        assert_eq!(current(), None);
    }

    #[test]
    fn formats_limits() {
        assert_eq!(duration_text(Duration::from_secs(270)), "270s");
        assert_eq!(duration_text(Duration::from_millis(1500)), "1500ms");
    }
}
