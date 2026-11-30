//! Diagnostics from a cargo check that has seen the code as it is now.
//!
//! The diagnostics rustc gives — the ones anyone actually wants — only ever
//! arrive as the published results of a check, and a check takes as long as it
//! takes. Asking rust-analyzer for one and waiting for it to end is the only way
//! to answer with the code in front of us rather than with whatever was last
//! reported about it; and when the wait runs out, the answer has to say so,
//! because an empty list reads as "compiles".

use anyhow::Result;
use serde_json::{json, Value};
use std::{collections::HashMap, sync::atomic::Ordering, time::Duration};
use tokio::{sync::watch, time::Instant};
use tracing::{info, warn};

use super::{client::RustAnalyzerClient, connection::Flycheck};
use crate::config::{
    request_timeout, workspace_load_wait, FLYCHECK_REQUEST_ATTEMPTS, FLYCHECK_RESTART_GRACE_MILLIS,
    FLYCHECK_START_TIMEOUT_SECS,
};

/// What rust-analyzer marks the diagnostics it worked out itself with, as
/// opposed to the ones it read out of a cargo check.
const ANALYSIS_SOURCE: &str = "rust-analyzer";

/// Longest stretch a wait for a check goes without looking whether
/// rust-analyzer is still there.
const LIVENESS_SLICE: Duration = Duration::from_millis(500);

/// How far a diagnostics report can be relied on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    /// A cargo check that saw the code as it is now ran to its end.
    Checked,
    /// The settings turn cargo checks off, so there is only rust-analyzer's
    /// own analysis, and waiting would not add to it.
    ChecksOff,
    /// rust-analyzer was still loading the workspace when the wait ran out.
    StillLoading,
    /// The cargo check was still running when the wait ran out.
    CheckRunning,
    /// rust-analyzer never started the cargo check it was asked for.
    NoCheck,
    /// The whole workspace was asked about, and the settings have
    /// rust-analyzer check one package at a time: there is no check of
    /// everything to ask for.
    PackageChecksOnly,
}

impl Coverage {
    /// Whether nothing was still going on that could add to the report.
    pub fn is_complete(self) -> bool {
        matches!(self, Coverage::Checked | Coverage::ChecksOff)
    }

    /// What a reader of the report has to know about it, if anything.
    pub fn note(self) -> Option<&'static str> {
        match self {
            Coverage::Checked => None,
            Coverage::ChecksOff => Some(
                "cargo check is turned off for this server (checkOnSave is false), so these are \
                 only the diagnostics rust-analyzer works out itself. Errors only the compiler \
                 finds, such as borrow-check errors, are not among them.",
            ),
            Coverage::StillLoading => Some(
                "rust-analyzer was still loading the workspace when this was reported, so these \
                 diagnostics may be incomplete; an empty list does not mean the code compiles. \
                 Ask again for the rest.",
            ),
            Coverage::CheckRunning => Some(
                "The cargo check of the code as it is now had not finished when this was \
                 reported, so these diagnostics may be incomplete or out of date; an empty list \
                 does not mean the code compiles. Ask again for the rest.",
            ),
            Coverage::NoCheck => Some(
                "rust-analyzer did not start the cargo check it was asked for, so these are at \
                 most the diagnostics it works out itself; an empty list does not mean the code \
                 compiles. Ask again, or run cargo check.",
            ),
            Coverage::PackageChecksOnly => Some(
                "This server runs with check.workspace=false, which has rust-analyzer check the \
                 package of one file at a time and never the whole workspace. This report holds \
                 what those checks said so far and rust-analyzer's own analysis of the files it \
                 has open; a package nobody asked about is missing from it. Ask for the \
                 diagnostics of a file in it, or run cargo check.",
            ),
        }
    }
}

/// Diagnostics, and how far they can be relied on.
pub struct FreshDiagnostics {
    pub items: Value,
    pub coverage: Coverage,
}

/// What the cargo checks that ran to their end covered, by the number each was
/// asked for under.
#[derive(Debug, Default)]
pub struct FinishedChecks {
    /// The last finished check asked for the whole workspace.
    whole: u64,
    /// The last finished check asked for on behalf of each document. Whether
    /// such a check reaches beyond the document's own package is up to
    /// rust-analyzer's `check.workspace` setting, so it is only taken to cover
    /// that document.
    by_document: HashMap<String, u64>,
}

impl FinishedChecks {
    /// Whether a check asked for after number `asked_before` — after the
    /// caller's code was in place, that is — ran to its end and covers `uri`,
    /// or the whole workspace when there is none.
    fn covers(&self, uri: Option<&str>, asked_before: u64) -> bool {
        self.whole > asked_before
            || uri.is_some_and(|uri| {
                self.by_document
                    .get(uri)
                    .is_some_and(|number| *number > asked_before)
            })
    }

    fn record(&mut self, uri: Option<&str>, number: u64) {
        match uri {
            Some(uri) => {
                self.by_document.insert(uri.to_string(), number);
            }
            None => self.whole = number,
        }
    }
}

/// Waits until rust-analyzer's checks reach `condition`, giving up at `until`.
async fn wait_for(
    progress: &mut watch::Receiver<Flycheck>,
    until: Instant,
    condition: impl Fn(&Flycheck) -> bool,
) -> bool {
    let wait = async {
        loop {
            if condition(&progress.borrow_and_update()) {
                return true;
            }
            // Only fails once the client is gone, and then nothing is coming.
            if progress.changed().await.is_err() {
                return false;
            }
        }
    };

    tokio::time::timeout_at(until, wait).await.unwrap_or(false)
}

impl RustAnalyzerClient {
    /// Diagnostics for `uri` from a cargo check that has seen the file as it
    /// is now, as far as one could be had.
    pub async fn fresh_diagnostics(&self, uri: &str) -> Result<FreshDiagnostics> {
        let coverage = self.check_code_as_it_is(Some(uri)).await?;
        Ok(FreshDiagnostics {
            items: self.current_diagnostics(uri).await?,
            coverage,
        })
    }

    /// Diagnostics for every file there is something to say about, from a
    /// cargo check that has seen the workspace as it is now, as far as one
    /// could be had.
    pub async fn fresh_workspace_diagnostics(&self) -> Result<FreshDiagnostics> {
        let coverage = self.check_code_as_it_is(None).await?;
        Ok(FreshDiagnostics {
            items: self.workspace_diagnostics().await?,
            coverage,
        })
    }

    /// Whether the settings leave cargo checks on. rust-analyzer runs a check
    /// it is asked for outright even with `checkOnSave` off, so a host that
    /// turned checks off — to keep cargo out of its build directory, say — is
    /// only obeyed if none is asked for.
    fn checks_enabled(&self) -> bool {
        match self.settings.get("checkOnSave") {
            Some(Value::Bool(enabled)) => *enabled,
            // The older spelling of the same setting.
            Some(Value::Object(old)) => old.get("enable") != Some(&Value::Bool(false)),
            _ => true,
        }
    }

    /// Gets a cargo check of the code as it is now behind us: of the package
    /// of `uri`, or of everything when there is none.
    async fn check_code_as_it_is(&self, uri: Option<&str>) -> Result<Coverage> {
        // Read before anything is waited for: every check asked for from here
        // on has seen the caller's code.
        let asked_before = self.checks_asked.load(Ordering::Acquire);

        // A report on a workspace rust-analyzer is still loading covers the
        // part of it that has been reached, and a file it has not reached
        // looks exactly like a file with nothing wrong with it. No check is
        // asked for either: a request about a document that has no source root
        // yet is what rust-analyzer 1.97 and 1.98 exit on.
        if !self.wait_until_loaded(workspace_load_wait()).await {
            if self.is_dead() {
                return Err(self.died_error().into());
            }
            warn!("rust-analyzer is still loading the workspace; reporting on what it has");
            return Ok(Coverage::StillLoading);
        }

        if !self.checks_enabled() {
            return Ok(Coverage::ChecksOff);
        }
        // Asked for a check without naming a file, rust-analyzer then starts
        // none at all.
        if uri.is_none() && self.settings.pointer("/check/workspace") == Some(&Value::Bool(false)) {
            return Ok(Coverage::PackageChecksOnly);
        }

        let mut finished = self.check_turn.lock().await;
        if finished.covers(uri, asked_before) {
            return Ok(Coverage::Checked);
        }

        let coverage = self.run_check(uri, &mut finished).await?;
        if self.is_dead() {
            return Err(self.died_error().into());
        }
        Ok(coverage)
    }

    /// Asks rust-analyzer for a cargo check and waits for it to end.
    async fn run_check(
        &self,
        uri: Option<&str>,
        finished: &mut FinishedChecks,
    ) -> Result<Coverage> {
        let deadline = Instant::now() + request_timeout();
        let before = self.flycheck.borrow().clone();
        let mut progress = self.flycheck.subscribe();
        let number = self.checks_asked.fetch_add(1, Ordering::AcqRel) + 1;
        // Without a document rust-analyzer checks every workspace it has.
        let params = json!({ "textDocument": uri.map(|uri| json!({ "uri": uri })) });

        // Waiting was given up on before, and nothing has reported a check
        // since: a rust-analyzer too old to report them. One that turns up
        // after all makes this false again, and the waiting resumes.
        if self.gave_up_on_checks.load(Ordering::Acquire) && before.never_ran_one() {
            self.ask_for_check(&params).await?;
            return Ok(Coverage::NoCheck);
        }

        // Waiting for the check to start is a step of its own, because it may
        // never do: the request can be dropped along with the analysis it was
        // working from. Ask again a few times for that case.
        let mut started = false;
        for attempt in 1..=FLYCHECK_REQUEST_ATTEMPTS {
            if attempt > 1 {
                info!("Asking for a cargo check again ({:?})", uri);
            }
            self.ask_for_check(&params).await?;
            let until =
                deadline.min(Instant::now() + Duration::from_secs(FLYCHECK_START_TIMEOUT_SECS));
            started = wait_for(&mut progress, until, |flycheck| {
                flycheck.started_since(&before)
            })
            .await;
            if started || self.is_dead() || Instant::now() >= deadline {
                break;
            }
        }
        if !started {
            // Nothing has ever reported a check here, so take it that nothing
            // will and stop making every later call sit the same wait out.
            if self.flycheck.borrow().never_ran_one() {
                warn!("rust-analyzer has yet to report a cargo check; not waiting for one");
                self.gave_up_on_checks.store(true, Ordering::Release);
            }
            return Ok(Coverage::NoCheck);
        }

        if !self
            .wait_for_checks_to_end(&mut progress, &before, deadline)
            .await
        {
            warn!(
                "The cargo check ({:?}) is still running, reporting early",
                uri
            );
            return Ok(Coverage::CheckRunning);
        }

        finished.record(uri, number);
        Ok(Coverage::Checked)
    }

    async fn ask_for_check(&self, params: &Value) -> Result<()> {
        self.flycheck
            .send_modify(|flycheck| flycheck.stir(Instant::now()));
        self.send_notification("rust-analyzer/runFlycheck", Some(params.clone()))
            .await
    }

    /// Waits until a check begun since `before` has ended and rust-analyzer
    /// has had its time to begin another. Returns false at `deadline`, or when
    /// rust-analyzer is gone.
    ///
    /// The second half is what tells a finished check from a cancelled one:
    /// both end the same way, but a cancelled one is followed by the check it
    /// made way for.
    async fn wait_for_checks_to_end(
        &self,
        progress: &mut watch::Receiver<Flycheck>,
        before: &Flycheck,
        deadline: Instant,
    ) -> bool {
        let grace = Duration::from_millis(FLYCHECK_RESTART_GRACE_MILLIS);
        loop {
            let now = Instant::now();
            if self.is_dead() || now >= deadline {
                return false;
            }

            let state = progress.borrow_and_update().clone();
            let mut wake = now + LIVENESS_SLICE;
            if state.caught_up_with(before) {
                match state.quiet_from(grace) {
                    Some(quiet) if quiet > now => wake = wake.min(quiet),
                    _ => return true,
                }
            }

            tokio::select! {
                _ = tokio::time::sleep_until(wake.min(deadline)) => {}
                changed = progress.changed() => {
                    if changed.is_err() {
                        return false;
                    }
                }
            }
        }
    }

    /// Everything known about `uri` as it stands: what rust-analyzer works out
    /// itself, asked for afresh, and what the last cargo check said.
    ///
    /// The two halves have to be come by differently. rust-analyzer publishes
    /// its own analysis when it gets round to it, and one worked out before a
    /// change can arrive after it — but the same analysis can simply be asked
    /// for, and the answer then describes the content rust-analyzer holds.
    /// Cargo's half cannot be asked for at all: it exists only as the
    /// published results of a check.
    pub(super) async fn current_diagnostics(&self, uri: &str) -> Result<Value> {
        let params = json!({ "textDocument": { "uri": uri } });
        // Asked before the published half is read: rust-analyzer publishes a
        // check's results before it reports the check as over, and its answer
        // to this request cannot overtake what it published before it.
        let analysed = match self
            .send_request("textDocument/diagnostic", Some(params))
            .await
        {
            Ok(pulled) => pulled.get("items").and_then(Value::as_array).cloned(),
            // A rust-analyzer that cannot be asked leaves the published
            // reports as all there is. A request that timed out, was refused
            // or died with rust-analyzer says nothing about the file, and
            // passing it over would make the file look clean.
            Err(e) if e.is_no_result() => None,
            Err(e) => return Err(anyhow::Error::new(e)),
        };

        let published = self.published_diagnostics(uri).await;
        let Some(analysed) = analysed else {
            return Ok(json!(published));
        };

        let from_cargo = published
            .into_iter()
            .filter(|diagnostic| diagnostic["source"] != ANALYSIS_SOURCE);
        Ok(json!(analysed
            .into_iter()
            .chain(from_cargo)
            .collect::<Vec<_>>()))
    }

    /// What rust-analyzer last published about `uri`, and nothing else.
    async fn published_diagnostics(&self, uri: &str) -> Vec<Value> {
        self.diagnostics
            .lock()
            .await
            .get(uri)
            .cloned()
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_covers_a_caller_only_if_it_was_asked_for_after_the_caller_arrived() {
        let mut finished = FinishedChecks::default();
        finished.record(Some("file:///a.rs"), 3);

        // The caller arrived when two checks had been asked for: the third saw its code.
        assert!(finished.covers(Some("file:///a.rs"), 2));
        // The caller arrived after the third was asked for: it may have run before the edit.
        assert!(!finished.covers(Some("file:///a.rs"), 3));
    }

    #[test]
    fn a_check_of_one_document_covers_neither_another_document_nor_the_workspace() {
        let mut finished = FinishedChecks::default();
        finished.record(Some("file:///a.rs"), 3);

        assert!(!finished.covers(Some("file:///b.rs"), 2));
        assert!(!finished.covers(None, 2));
    }

    #[test]
    fn a_check_of_the_workspace_covers_every_document() {
        let mut finished = FinishedChecks::default();
        finished.record(None, 3);

        assert!(finished.covers(Some("file:///b.rs"), 2));
        assert!(finished.covers(None, 2));
        assert!(!finished.covers(None, 3));
    }

    const CHECK: &str = "rust-analyzer/flycheck/0";
    const GRACE: Duration = Duration::from_millis(FLYCHECK_RESTART_GRACE_MILLIS);

    fn client() -> std::sync::Arc<RustAnalyzerClient> {
        std::sync::Arc::new(RustAnalyzerClient::new(
            std::path::PathBuf::from("."),
            std::sync::Arc::new(Value::Null),
        ))
    }

    /// Runs the wait for a check asked for now, in the background.
    fn wait_in_background(
        client: &std::sync::Arc<RustAnalyzerClient>,
        deadline: Duration,
    ) -> tokio::task::JoinHandle<bool> {
        let before = client.flycheck.borrow().clone();
        client
            .flycheck
            .send_modify(|flycheck| flycheck.stir(Instant::now()));
        let mut progress = client.flycheck.subscribe();
        let client = std::sync::Arc::clone(client);
        let deadline = Instant::now() + deadline;
        tokio::spawn(async move {
            client
                .wait_for_checks_to_end(&mut progress, &before, deadline)
                .await
        })
    }

    #[tokio::test(start_paused = true)]
    async fn a_check_that_ends_long_after_it_was_asked_for_is_over_at_once() {
        let client = client();
        let wait = wait_in_background(&client, Duration::from_secs(60));

        client
            .flycheck
            .send_modify(|flycheck| flycheck.begin(CHECK));
        tokio::time::sleep(GRACE * 4).await;
        assert!(!wait.is_finished());

        let ended = Instant::now();
        client.flycheck.send_modify(|flycheck| flycheck.end(CHECK));
        assert!(wait.await.unwrap());
        assert_eq!(Instant::now(), ended);
    }

    #[tokio::test(start_paused = true)]
    async fn a_check_that_ends_right_away_is_only_over_once_no_other_can_follow() {
        let client = client();
        let asked = Instant::now();
        let wait = wait_in_background(&client, Duration::from_secs(60));

        client
            .flycheck
            .send_modify(|flycheck| flycheck.begin(CHECK));
        client.flycheck.send_modify(|flycheck| flycheck.end(CHECK));

        assert!(wait.await.unwrap());
        assert_eq!(Instant::now(), asked + GRACE);
    }

    #[tokio::test(start_paused = true)]
    async fn a_check_that_follows_a_cancelled_one_is_waited_for() {
        let client = client();
        let wait = wait_in_background(&client, Duration::from_secs(60));

        // Cancelled to make way for the next one, which begins a moment later.
        client
            .flycheck
            .send_modify(|flycheck| flycheck.begin(CHECK));
        client.flycheck.send_modify(|flycheck| flycheck.end(CHECK));
        tokio::time::sleep(GRACE / 2).await;
        client
            .flycheck
            .send_modify(|flycheck| flycheck.begin(CHECK));

        tokio::time::sleep(GRACE * 4).await;
        assert!(!wait.is_finished(), "the second check is still running");

        client.flycheck.send_modify(|flycheck| flycheck.end(CHECK));
        assert!(wait.await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn a_save_by_another_caller_puts_the_end_of_the_wait_off() {
        let client = client();
        let wait = wait_in_background(&client, Duration::from_secs(60));
        client
            .flycheck
            .send_modify(|flycheck| flycheck.begin(CHECK));
        tokio::time::sleep(GRACE * 4).await;

        // rust-analyzer will end this check and begin another for the save.
        let saved = Instant::now();
        client.flycheck.send_modify(|flycheck| flycheck.stir(saved));
        client.flycheck.send_modify(|flycheck| flycheck.end(CHECK));

        assert!(wait.await.unwrap());
        assert_eq!(Instant::now(), saved + GRACE);
    }

    #[tokio::test(start_paused = true)]
    async fn a_check_that_does_not_end_is_given_up_on_at_the_deadline() {
        let client = client();
        let asked = Instant::now();
        let wait = wait_in_background(&client, Duration::from_secs(7));

        client
            .flycheck
            .send_modify(|flycheck| flycheck.begin(CHECK));

        assert!(!wait.await.unwrap());
        assert_eq!(Instant::now(), asked + Duration::from_secs(7));
    }

    #[test]
    fn only_a_report_nothing_could_add_to_counts_as_complete() {
        assert!(Coverage::Checked.is_complete());
        assert!(Coverage::Checked.note().is_none());
        // Complete for what the host asked for, but the reader has to know what is missing.
        assert!(Coverage::ChecksOff.is_complete());
        assert!(Coverage::ChecksOff.note().is_some());
        for partial in [
            Coverage::StillLoading,
            Coverage::CheckRunning,
            Coverage::NoCheck,
            Coverage::PackageChecksOnly,
        ] {
            assert!(!partial.is_complete());
            assert!(partial.note().is_some());
        }
    }
}
