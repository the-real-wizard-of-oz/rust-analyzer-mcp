//! Diagnostics from a cargo check that has seen the code as it is now.
//!
//! The diagnostics rustc gives — the ones anyone actually wants — only ever
//! arrive as the published results of a check, and a check takes as long as it
//! takes. Asking rust-analyzer for one and waiting for it to end is the only way
//! to answer with the code in front of us rather than with whatever was last
//! reported about it; and when the wait runs out, the answer has to say so,
//! because an empty list reads as "compiles".
//!
//! # What "the check has finished" rests on
//!
//! rust-analyzer says neither which request a check belongs to, nor whether a
//! check that ended ran to its end or was cancelled to make way for another.
//! Both are inferred here from the order and the timing of what it reports,
//! and the inference holds only while rust-analyzer reacts within fixed
//! windows. `complete: true` is as good as these assumptions and no better.
//! Figures are from rust-analyzer 1.99 on an idle machine.
//!
//! Where one fails, the cost is one of two kinds. *Stale*: a report marked
//! complete may lack what the compiler says about the code as it is now.
//! *Late*: a report is marked incomplete, or takes longer, with nothing wrong
//! in what it says.
//!
//! - A cancelled check is followed by the beginning of the check it made way
//!   for within [`FLYCHECK_RESTART_WINDOW_MILLIS`] of its end as seen here.
//!   Measured: 63 to 65 ms; rust-analyzer collects its reasons to check for
//!   50 ms before it starts one, and a stalled main loop or a slow start of
//!   cargo lengthens the pause. Stale: the cancelled check passes for one
//!   that ran to its end.
//! - rust-analyzer acts on a request for a check within
//!   [`FLYCHECK_RESTART_GRACE_MILLIS`] of its being sent, or else within the
//!   restart window after the end of what was running then. Otherwise the
//!   quiet after an older check can be reached with ours not yet begun. That
//!   alone is caught, since a check has to have begun after the request was
//!   made; it turns stale only together with the next assumption.
//! - The beginning of a check is reported here before a request made after it
//!   is written. A check started before the caller's edit was on disk, whose
//!   beginning arrives only after the caller's request, counts as begun for
//!   that request. Stale, together with the one before.
//! - After a workspace load that ended a running check, rust-analyzer begins a
//!   check of its own within the grace of reporting itself loaded (measured:
//!   65 ms). Stale: a check ended by a quick reload passes for a finished one.
//! - Asked to check everything, rust-analyzer begins the check of every
//!   workspace it holds within the restart window of the first of them
//!   ending. Right after a load no workspace's check has been heard of, and
//!   the first to begin counts for all. Stale for the workspaces whose check
//!   had not begun.
//! - With `check.workspace=false`, the check that begins after a request is
//!   the one asked for. Nothing else this server sends starts a check; an
//!   editor on the same rust-analyzer would, and there is none. Stale.
//! - What a check publishes arrives before its end is reported (observed:
//!   about 4 ms before) or within the restart window after it. Stale.
//! - cargo notices the edit. It goes by the file's modification time, and an
//!   edit within the timestamp's granularity of the previous check is not
//!   seen. Stale.
//! - Every check that begins is reported to end. Late: a check that never ends
//!   keeps every later report incomplete until rust-analyzer is restarted.
//! - A check begins within [`FLYCHECK_START_TIMEOUT_SECS`] of a request. Late:
//!   it is asked for again, which ends a check that did begin after all, and
//!   after [`FLYCHECK_REQUEST_ATTEMPTS`] requests the report says that none
//!   started.
//! - A workspace reported as loaded is still loaded when a request goes out;
//!   the report of a new load may be on its way. Late: the check is ended by
//!   that load, and the report says the workspace was loading.
//!
//! # What a report on one file does not cover
//!
//! A report on one file is marked incomplete when that file changed or was
//! closed during the call, not when another file did: another caller at work
//! elsewhere would otherwise keep every report from ever being complete. A
//! change to another file of the same crate can still change what the compiler
//! says about this one; the report then describes the crate as the check saw
//! it. A report on the whole workspace is marked incomplete by any change.

use anyhow::Result;
use serde_json::{json, Value};
use std::{collections::HashMap, sync::atomic::Ordering, time::Duration};
use tokio::{sync::watch, time::Instant};
use tracing::{info, warn};

use super::{client::RustAnalyzerClient, connection::Flycheck};
use crate::config::{
    request_timeout, workspace_load_wait, FLYCHECK_REQUEST_ATTEMPTS, FLYCHECK_RESTART_GRACE_MILLIS,
    FLYCHECK_RESTART_WINDOW_MILLIS, FLYCHECK_START_TIMEOUT_SECS,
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
    /// own analysis. Asking again changes nothing, but the compiler's half of
    /// the report is missing all the same.
    ChecksOff,
    /// rust-analyzer was still loading the workspace when the wait ran out.
    StillLoading,
    /// No cargo check of the code as it is now is known to have run to its
    /// end: one was still running when the caller's time was up, or the code
    /// was seen to change while it ran.
    CheckRunning,
    /// rust-analyzer never started the cargo check it was asked for.
    NoCheck,
    /// The whole workspace was asked about, and the settings have
    /// rust-analyzer check one package at a time: there is no check of
    /// everything to ask for.
    PackageChecksOnly,
}

impl Coverage {
    /// Whether the report holds what the compiler has to say about the code
    /// as it is now. Anything less must not pass for it: an empty list that
    /// claims to be complete reads as "compiles".
    pub fn is_complete(self) -> bool {
        self == Coverage::Checked
    }

    /// What a reader of the report has to know about it, if anything.
    pub fn note(self) -> Option<&'static str> {
        match self {
            Coverage::Checked => None,
            Coverage::ChecksOff => Some(
                "cargo check is turned off for this server (checkOnSave is false), so these are \
                 only the diagnostics rust-analyzer works out itself. Errors only the compiler \
                 finds, such as borrow-check errors, are not among them; an empty list does not \
                 mean the code compiles. Asking again changes nothing: run cargo check.",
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

/// What cargo checks published, by document, as far as a report needs it.
pub(super) type Published = HashMap<String, Vec<Value>>;

/// What one check that was asked for covers.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Reach {
    /// Every workspace rust-analyzer has.
    Everything,
    /// The package of this document and no more.
    PackageOf(String),
}

/// A request for a cargo check, and what was known when it was made.
#[derive(Clone, Debug)]
struct Asked {
    /// The number the check was asked for under.
    number: u64,
    reach: Reach,
    /// rust-analyzer's checks as they stood just before the request.
    before: Flycheck,
}

impl Asked {
    /// Whether the check covers `uri` (the whole workspace when there is
    /// none) and was asked for after number `asked_before`, that is, after
    /// the caller's code was in place.
    fn covers(&self, uri: Option<&str>, asked_before: u64) -> bool {
        self.number > asked_before
            && match (&self.reach, uri) {
                (Reach::Everything, _) => true,
                (Reach::PackageOf(document), Some(uri)) => document == uri,
                (Reach::PackageOf(_), None) => false,
            }
    }
}

/// What the cargo checks that ran to their end covered, by the number each was
/// asked for under.
#[derive(Debug, Default)]
pub struct FinishedChecks {
    /// The last finished check that covered every workspace.
    whole: u64,
    /// The last finished check of each document's package alone.
    by_document: HashMap<String, u64>,
    /// A check whose caller ran out of time waiting for it. Asking for another
    /// would end it to start it over, so whoever it covers waits for it.
    left_running: Option<Asked>,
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

    fn record(&mut self, reach: &Reach, number: u64) {
        match reach {
            Reach::PackageOf(uri) => {
                self.by_document.insert(uri.clone(), number);
            }
            Reach::Everything => self.whole = number,
        }
    }
}

/// How asking for a check went.
enum Start {
    /// rust-analyzer began the check.
    Began(Box<Asked>),
    /// rust-analyzer went back to loading the workspace.
    Loading,
    /// rust-analyzer began no check, however often it was asked.
    Never,
    /// The caller's time was up before a check could be seen to begin.
    OutOfTime,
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
        let changes_before = self.changes_seen(Some(uri));
        let (coverage, mut published) = self.check_code_as_it_is(Some(uri)).await?;
        let items = self
            .analysed_and_published(uri, published.remove(uri).unwrap_or_default())
            .await?;
        Ok(FreshDiagnostics {
            items,
            coverage: self.unless_changed_since(Some(uri), changes_before, coverage),
        })
    }

    /// Diagnostics for every file there is something to say about, from a
    /// cargo check that has seen the workspace as it is now, as far as one
    /// could be had.
    pub async fn fresh_workspace_diagnostics(&self) -> Result<FreshDiagnostics> {
        let changes_before = self.changes_seen(None);
        let (coverage, published) = self.check_code_as_it_is(None).await?;
        let items = self.workspace_diagnostics(published).await?;
        Ok(FreshDiagnostics {
            items,
            coverage: self.unless_changed_since(None, changes_before, coverage),
        })
    }

    /// How far a report on `uri` (or the workspace) could be relied on, for
    /// the tests that play rust-analyzer's part.
    #[cfg(test)]
    async fn coverage_of_a_check(&self, uri: Option<&str>) -> Result<Coverage> {
        Ok(self.check_code_as_it_is(uri).await?.0)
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

    /// Whether the settings have rust-analyzer check the package of one file
    /// at a time and never everything.
    fn checks_packages_only(&self) -> bool {
        self.settings.pointer("/check/workspace") == Some(&Value::Bool(false))
    }

    /// What a check asked for on behalf of `uri` covers.
    ///
    /// By default rust-analyzer checks whole workspaces, whatever the file it
    /// is asked about, so everything is asked for: such a request cannot go
    /// astray the way one about a file can, and its check covers every other
    /// caller as well. Only when the settings narrow a check down — to the
    /// file's package, or to whatever a command of the host's own does with
    /// the file it is given — is the check asked for the file alone.
    fn reach_of_a_check(&self, uri: Option<&str>) -> Reach {
        let narrowed = self.checks_packages_only()
            || self
                .settings
                .pointer("/check/overrideCommand")
                .is_some_and(|command| !command.is_null());
        match uri {
            Some(uri) if narrowed => Reach::PackageOf(uri.to_string()),
            _ => Reach::Everything,
        }
    }

    /// How often the code a report is about was seen to change so far: `uri`
    /// alone, or any document for a report on the workspace.
    ///
    /// A report on one file is unsettled only by that file changing or going
    /// away. Other files change whenever another caller is at work, and held
    /// against every report they would leave none of them complete for as
    /// long as anyone edits anything.
    fn changes_seen(&self, uri: Option<&str>) -> u64 {
        match uri {
            Some(uri) => self.document_changes.lock().get(uri).copied().unwrap_or(0),
            None => self.code_changes.load(Ordering::Acquire),
        }
    }

    /// A report worked out while the code it is about was seen to change is
    /// not a report on the code as it is now, whatever the check said.
    fn unless_changed_since(
        &self,
        uri: Option<&str>,
        changes_before: u64,
        coverage: Coverage,
    ) -> Coverage {
        if coverage == Coverage::Checked && self.changes_seen(uri) != changes_before {
            warn!(
                "The code changed while it was being checked; reporting that the check is not over"
            );
            return Coverage::CheckRunning;
        }
        coverage
    }

    /// Gets a cargo check of the code as it is now behind us: of the package
    /// of `uri`, or of everything when there is none. Returns how that went
    /// and what the checks have published about `uri`, or about every file.
    async fn check_code_as_it_is(&self, uri: Option<&str>) -> Result<(Coverage, Published)> {
        // Read before anything is waited for: every check asked for from here
        // on has seen the caller's code.
        let asked_before = self.checks_asked.load(Ordering::Acquire);
        let changes_before = self.changes_seen(uri);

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
            return Ok((Coverage::StillLoading, self.published(uri).await));
        }

        if !self.checks_enabled() {
            return Ok((Coverage::ChecksOff, self.published(uri).await));
        }
        // Asked for a check without naming a file, rust-analyzer then starts
        // none at all.
        if uri.is_none() && self.checks_packages_only() {
            return Ok((Coverage::PackageChecksOnly, self.published(uri).await));
        }

        // One limit for the wait for a turn and the check together: a caller
        // behind others would otherwise wait out each of their checks in full
        // before its own time even began.
        let deadline = Instant::now() + request_timeout();
        let Ok(mut finished) = tokio::time::timeout_at(deadline, self.check_turn.lock()).await
        else {
            warn!(
                "The cargo checks asked for before this one ({:?}) took all its time; reporting early",
                uri
            );
            return Ok((Coverage::CheckRunning, self.published(uri).await));
        };

        let coverage = self
            .run_check(uri, asked_before, &mut finished, deadline)
            .await?;
        // Read while the turn is still held: the next caller's request has
        // rust-analyzer take back what this check published.
        let published = self.published(uri).await;
        drop(finished);

        if self.is_dead() {
            return Err(self.died_error().into());
        }
        Ok((
            self.unless_changed_since(uri, changes_before, coverage),
            published,
        ))
    }

    /// Sees to it that a cargo check which covers `uri` and has seen the
    /// caller's code has run to its end, by `deadline`.
    async fn run_check(
        &self,
        uri: Option<&str>,
        asked_before: u64,
        finished: &mut FinishedChecks,
        deadline: Instant,
    ) -> Result<Coverage> {
        let reach = self.reach_of_a_check(uri);
        let mut progress = self.flycheck.subscribe();

        // The check to wait for. None is asked for when one that covers the
        // caller has finished, or was left running by a caller before: asking
        // again would end that one to start it over.
        let covered = finished.covers(uri, asked_before);
        let mut asked = None;
        if !covered {
            // One that does not cover the caller is about to be ended by the
            // request the caller makes instead, so it is forgotten either way.
            asked = finished
                .left_running
                .take()
                .filter(|left| left.covers(uri, asked_before));
        }

        if Instant::now() >= deadline {
            Self::leave_running(finished, asked);
            return Ok(Coverage::CheckRunning);
        }

        if !covered && asked.is_none() {
            match self
                .ask_until_started(&reach, &mut progress, deadline)
                .await?
            {
                Start::Began(request) => asked = Some(*request),
                Start::Loading => return Ok(Coverage::StillLoading),
                Start::Never => return Ok(Coverage::NoCheck),
                Start::OutOfTime => return Ok(Coverage::CheckRunning),
            }
        }

        let since = asked.as_ref().map(|request| &request.before);
        if !self
            .wait_for_checks_to_end(&mut progress, since, deadline)
            .await
        {
            warn!(
                "The cargo check ({:?}) is still running, reporting early",
                uri
            );
            Self::leave_running(finished, asked);
            return Ok(Coverage::CheckRunning);
        }
        // A reload ends the checks in flight, and none of them ran out.
        if !self.is_loaded() {
            return Ok(Coverage::StillLoading);
        }

        if let Some(request) = &asked {
            finished.record(&request.reach, request.number);
        }
        Ok(Coverage::Checked)
    }

    /// Notes the check a caller ran out of time waiting for, for those after
    /// it. A caller that asked for none leaves the note of the one before it.
    fn leave_running(finished: &mut FinishedChecks, asked: Option<Asked>) {
        if asked.is_some() {
            finished.left_running = asked;
        }
    }

    /// Asks rust-analyzer for a cargo check until one begins.
    ///
    /// Waiting for the check to start is a step of its own, because it may
    /// never do: a request about a file can be dropped along with the analysis
    /// it was working from. Asked again a few times for that case.
    async fn ask_until_started(
        &self,
        reach: &Reach,
        progress: &mut watch::Receiver<Flycheck>,
        deadline: Instant,
    ) -> Result<Start> {
        // The number first: a caller that arrived before it is taken counts
        // this check as one that saw its code, and `before` then has to be
        // no older than that caller's arrival.
        let number = self.checks_asked.fetch_add(1, Ordering::AcqRel) + 1;
        let before = self.flycheck.borrow().clone();
        // Without a document rust-analyzer checks every workspace it has.
        let params = match reach {
            Reach::Everything => json!({ "textDocument": null }),
            Reach::PackageOf(uri) => json!({ "textDocument": { "uri": uri } }),
        };

        // Waiting was given up on before, and nothing has reported a check
        // since: a rust-analyzer too old to report them. One that turns up
        // after all makes this false again, and the waiting resumes.
        if self.gave_up_on_checks.load(Ordering::Acquire) && before.never_ran_one() {
            if !self.is_loaded() {
                return Ok(Start::Loading);
            }
            self.ask_for_check(&params).await?;
            return Ok(Start::Never);
        }

        for attempt in 1..=FLYCHECK_REQUEST_ATTEMPTS {
            // A load may have begun since the caller last looked, and a check
            // request during one is what rust-analyzer 1.97 and 1.98 exit on.
            if !self.is_loaded() {
                return Ok(Start::Loading);
            }
            if attempt > 1 {
                info!("Asking for a cargo check again ({:?})", reach);
            }
            self.ask_for_check(&params).await?;
            let until =
                deadline.min(Instant::now() + Duration::from_secs(FLYCHECK_START_TIMEOUT_SECS));
            let started = wait_for(progress, until, |flycheck| match reach {
                // One check per workspace: all of them have to have begun.
                Reach::Everything => flycheck.every_check_started_since(&before),
                Reach::PackageOf(_) => flycheck.started_since(&before),
            })
            .await;
            if started {
                return Ok(Start::Began(Box::new(Asked {
                    number,
                    reach: reach.clone(),
                    before,
                })));
            }
            if self.is_dead() {
                break;
            }
            // Cut short, the wait says nothing about whether rust-analyzer
            // starts checks at all.
            if Instant::now() >= deadline {
                return Ok(Start::OutOfTime);
            }
        }

        // Nothing has ever reported a check here, so take it that nothing
        // will and stop making every later call sit the same wait out.
        if self.flycheck.borrow().never_ran_one() {
            warn!("rust-analyzer has yet to report a cargo check; not waiting for one");
            self.gave_up_on_checks.store(true, Ordering::Release);
        }
        Ok(Start::Never)
    }

    async fn ask_for_check(&self, params: &Value) -> Result<()> {
        self.flycheck
            .send_modify(|flycheck| flycheck.asked(Instant::now()));
        self.send_notification("rust-analyzer/runFlycheck", Some(params.clone()))
            .await
    }

    /// Waits until no check is running any more and rust-analyzer has had its
    /// time to begin another; with `since`, also until a check begun after
    /// that state has ended. Returns false at `deadline`, or when
    /// rust-analyzer is gone.
    ///
    /// The time to begin another is what tells a finished check from a
    /// cancelled one: both end the same way, but a cancelled one is followed
    /// by the check it made way for.
    async fn wait_for_checks_to_end(
        &self,
        progress: &mut watch::Receiver<Flycheck>,
        since: Option<&Flycheck>,
        deadline: Instant,
    ) -> bool {
        let grace = Duration::from_millis(FLYCHECK_RESTART_GRACE_MILLIS);
        let restart = Duration::from_millis(FLYCHECK_RESTART_WINDOW_MILLIS);
        loop {
            let now = Instant::now();
            if self.is_dead() || now >= deadline {
                return false;
            }

            let state = progress.borrow_and_update().clone();
            let mut wake = now + LIVENESS_SLICE;
            let ended = match since {
                Some(before) => state.caught_up_with(before),
                None => state.idle(),
            };
            if ended {
                match state.quiet_from(grace, restart) {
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
    /// itself, asked for afresh, and `published`, what the last cargo check
    /// said about it.
    ///
    /// The two halves have to be come by differently. rust-analyzer publishes
    /// its own analysis when it gets round to it, and one worked out before a
    /// change can arrive after it — but the same analysis can simply be asked
    /// for, and the answer then describes the content rust-analyzer holds.
    /// Cargo's half cannot be asked for at all: it exists only as the
    /// published results of a check, which is why the caller reads it at the
    /// moment it knows the check to be over.
    pub(super) async fn analysed_and_published(
        &self,
        uri: &str,
        published: Vec<Value>,
    ) -> Result<Value> {
        let params = json!({ "textDocument": { "uri": uri } });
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

    /// What rust-analyzer last published about `uri`, or about every file
    /// when there is none.
    async fn published(&self, uri: Option<&str>) -> Published {
        let all = self.diagnostics.lock().await;
        match uri {
            Some(uri) => all
                .get(uri)
                .map(|diagnostics| (uri.to_string(), diagnostics.clone()))
                .into_iter()
                .collect(),
            None => all.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_covers_a_caller_only_if_it_was_asked_for_after_the_caller_arrived() {
        let mut finished = FinishedChecks::default();
        finished.record(&Reach::PackageOf("file:///a.rs".to_string()), 3);

        // The caller arrived when two checks had been asked for: the third saw its code.
        assert!(finished.covers(Some("file:///a.rs"), 2));
        // The caller arrived after the third was asked for: it may have run before the edit.
        assert!(!finished.covers(Some("file:///a.rs"), 3));
    }

    #[test]
    fn a_check_of_one_document_covers_neither_another_document_nor_the_workspace() {
        let mut finished = FinishedChecks::default();
        finished.record(&Reach::PackageOf("file:///a.rs".to_string()), 3);

        assert!(!finished.covers(Some("file:///b.rs"), 2));
        assert!(!finished.covers(None, 2));
    }

    #[test]
    fn a_check_of_the_workspace_covers_every_document() {
        let mut finished = FinishedChecks::default();
        finished.record(&Reach::Everything, 3);

        assert!(finished.covers(Some("file:///b.rs"), 2));
        assert!(finished.covers(None, 2));
        assert!(!finished.covers(None, 3));
    }

    const CHECK: &str = "rust-analyzer/flycheck/0";
    const OTHER_CHECK: &str = "rust-analyzer/flycheck/1";
    const GRACE: Duration = Duration::from_millis(FLYCHECK_RESTART_GRACE_MILLIS);
    const RESTART: Duration = Duration::from_millis(FLYCHECK_RESTART_WINDOW_MILLIS);
    const A: &str = "file:///ws/a/src/lib.rs";
    const B: &str = "file:///ws/b/src/lib.rs";

    fn client() -> std::sync::Arc<RustAnalyzerClient> {
        client_with(Value::Null)
    }

    fn client_with(settings: Value) -> std::sync::Arc<RustAnalyzerClient> {
        std::sync::Arc::new(RustAnalyzerClient::new(
            std::path::PathBuf::from("."),
            std::sync::Arc::new(settings),
        ))
    }

    /// A client that counts as loaded and whose requests go somewhere: what
    /// rust-analyzer does in answer is played by the test.
    async fn loaded_client(settings: Value) -> (Client, tokio::process::Child) {
        let client = client_with(settings);
        let mut sink = tokio::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("cat is there to swallow what is sent");
        *client.stdin.lock().await = Some(tokio::io::BufWriter::new(sink.stdin.take().unwrap()));
        set_loaded(&client, true);
        (client, sink)
    }

    type Client = std::sync::Arc<RustAnalyzerClient>;

    fn set_loaded(client: &RustAnalyzerClient, loaded: bool) {
        client
            .progress
            .lock()
            .entry(crate::config::QUIESCENT_TOKEN.to_string())
            .or_insert_with(|| watch::channel(false).0)
            .send_replace(loaded);
    }

    /// Has `uri` (or the workspace) checked in the background.
    fn check_in_background(
        client: &Client,
        uri: Option<&'static str>,
    ) -> tokio::task::JoinHandle<Coverage> {
        let client = std::sync::Arc::clone(client);
        tokio::spawn(async move { client.coverage_of_a_check(uri).await.unwrap() })
    }

    fn asks(client: &RustAnalyzerClient) -> u64 {
        client.flycheck.borrow().asks()
    }

    /// Lets the callers in the background run until `count` checks were asked for.
    async fn until_asked(client: &RustAnalyzerClient, count: u64) {
        for _ in 0..10_000 {
            if asks(client) >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!(
            "{count} check(s) were never asked for, only {}",
            asks(client)
        );
    }

    /// Plays a check that begins `after` from now and runs for `takes`.
    async fn play_check(
        client: &RustAnalyzerClient,
        token: &str,
        after: Duration,
        takes: Duration,
    ) {
        tokio::time::sleep(after).await;
        client
            .flycheck
            .send_modify(|flycheck| flycheck.begin(token));
        tokio::time::sleep(takes).await;
        client
            .flycheck
            .send_modify(|flycheck| flycheck.end(token, Instant::now()));
    }

    const SOON: Duration = Duration::from_millis(60);
    const PACKAGE_CHECKS: &str = r#"{ "check": { "workspace": false } }"#;

    fn package_checks() -> Value {
        serde_json::from_str(PACKAGE_CHECKS).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_check_under_one_token_does_not_stand_in_for_one_that_never_began() {
        let (client, _sink) = loaded_client(Value::Null).await;
        // Two workspaces, each checked under a token of its own, as seen once.
        play_check(&client, CHECK, SOON, SOON).await;
        play_check(&client, OTHER_CHECK, SOON, SOON).await;
        tokio::time::sleep(GRACE * 2).await;

        let check = check_in_background(&client, Some(A));
        until_asked(&client, 1).await;
        // Only the other workspace's check runs.
        play_check(&client, OTHER_CHECK, SOON, SOON).await;

        assert_ne!(
            check.await.unwrap(),
            Coverage::Checked,
            "a check of another workspace was taken for the one asked for"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_check_of_everything_covers_a_caller_that_waited_its_turn_for_another_document() {
        let (client, _sink) = loaded_client(Value::Null).await;
        let turn = client.check_turn.lock().await;
        let first = check_in_background(&client, Some(A));
        let second = check_in_background(&client, Some(B));
        tokio::time::sleep(SOON).await;
        drop(turn);

        until_asked(&client, 1).await;
        play_check(&client, CHECK, SOON, SOON).await;

        assert_eq!(first.await.unwrap(), Coverage::Checked);
        assert_eq!(second.await.unwrap(), Coverage::Checked);
        assert_eq!(
            asks(&client),
            1,
            "with every check covering the whole workspace, one is enough for both"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn with_package_checks_the_check_of_one_document_does_not_cover_another() {
        let (client, _sink) = loaded_client(package_checks()).await;
        let turn = client.check_turn.lock().await;
        let first = check_in_background(&client, Some(A));
        tokio::time::sleep(SOON).await;
        let second = check_in_background(&client, Some(B));
        tokio::time::sleep(SOON).await;
        drop(turn);

        until_asked(&client, 1).await;
        play_check(&client, CHECK, SOON, SOON).await;
        assert_eq!(first.await.unwrap(), Coverage::Checked);

        until_asked(&client, 2).await;
        play_check(&client, CHECK, SOON, SOON).await;
        assert_eq!(second.await.unwrap(), Coverage::Checked);
    }

    #[tokio::test(start_paused = true)]
    async fn a_caller_gives_up_on_its_turn_when_its_time_is_up() {
        let (client, _sink) = loaded_client(Value::Null).await;
        let _held_by_another = client.check_turn.lock().await;
        let arrived = Instant::now();

        let check = check_in_background(&client, Some(A));
        let coverage = tokio::time::timeout(request_timeout() * 3, check)
            .await
            .expect("the caller waited for its turn without end")
            .unwrap();

        assert_eq!(coverage, Coverage::CheckRunning);
        assert_eq!(Instant::now(), arrived + request_timeout());
        assert_eq!(asks(&client), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_caller_whose_time_is_up_before_a_check_began_does_not_write_checks_off() {
        let (client, _sink) = loaded_client(Value::Null).await;
        let turn = client.check_turn.lock().await;
        let check = check_in_background(&client, Some(A));
        // Its turn comes with a second left: too little to see a check begin.
        tokio::time::sleep(request_timeout() - Duration::from_secs(1)).await;
        drop(turn);

        assert_eq!(check.await.unwrap(), Coverage::CheckRunning);
        assert!(
            !client.gave_up_on_checks.load(Ordering::Acquire),
            "a wait that was cut short says nothing about whether checks are reported"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_check_left_running_is_waited_for_by_those_it_covers_instead_of_asked_for_again() {
        let (client, _sink) = loaded_client(Value::Null).await;
        let turn = client.check_turn.lock().await;
        let first = check_in_background(&client, Some(A));
        // The second arrives later, so its time runs out later, but before the
        // first got to ask: the first one's check will have seen its code.
        tokio::time::sleep(request_timeout() / 2).await;
        let second = check_in_background(&client, Some(B));
        tokio::time::sleep(SOON).await;
        drop(turn);

        until_asked(&client, 1).await;
        tokio::time::sleep(SOON).await;
        client
            .flycheck
            .send_modify(|flycheck| flycheck.begin(CHECK));

        // The first caller's time runs out with the check still running.
        assert_eq!(first.await.unwrap(), Coverage::CheckRunning);
        tokio::time::sleep(Duration::from_secs(1)).await;
        client
            .flycheck
            .send_modify(|flycheck| flycheck.end(CHECK, Instant::now()));

        assert_eq!(second.await.unwrap(), Coverage::Checked);
        assert_eq!(
            asks(&client),
            1,
            "asking again would have ended the running check to start it over"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_reload_that_begins_while_a_check_fails_to_start_ends_the_asking() {
        let (client, _sink) = loaded_client(Value::Null).await;

        let check = check_in_background(&client, Some(A));
        until_asked(&client, 1).await;
        // The workspace changed shape and rust-analyzer loads it again.
        set_loaded(&client, false);

        assert_eq!(check.await.unwrap(), Coverage::StillLoading);
        assert_eq!(
            asks(&client),
            1,
            "a check was asked for while rust-analyzer was loading"
        );
    }

    /// Has `uri` (or the workspace) checked by a check that runs to its end,
    /// while `changed` is found changed on disk by another call.
    async fn coverage_with_a_change_meanwhile(
        uri: Option<&'static str>,
        changed: &str,
    ) -> Coverage {
        let (client, _sink) = loaded_client(Value::Null).await;

        let check = check_in_background(&client, uri);
        until_asked(&client, 1).await;
        tokio::time::sleep(SOON).await;
        client
            .flycheck
            .send_modify(|flycheck| flycheck.begin(CHECK));
        client.note_change_of(changed);
        tokio::time::sleep(SOON).await;
        client
            .flycheck
            .send_modify(|flycheck| flycheck.end(CHECK, Instant::now()));

        check.await.unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_to_the_file_itself_while_the_check_ran_leaves_the_report_unconfirmed() {
        assert_eq!(
            coverage_with_a_change_meanwhile(Some(A), A).await,
            Coverage::CheckRunning
        );
    }

    /// Another file changing is another caller at work; held against a report
    /// on this file, nobody's report would be complete while anyone edits.
    #[tokio::test(start_paused = true)]
    async fn a_change_to_another_file_while_the_check_ran_does_not_unsettle_a_report_on_one_file() {
        assert_eq!(
            coverage_with_a_change_meanwhile(Some(A), B).await,
            Coverage::Checked
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_to_any_file_while_the_check_ran_leaves_a_workspace_report_unconfirmed() {
        assert_eq!(
            coverage_with_a_change_meanwhile(None, B).await,
            Coverage::CheckRunning
        );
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
                .wait_for_checks_to_end(&mut progress, Some(&before), deadline)
                .await
        })
    }

    #[tokio::test(start_paused = true)]
    async fn a_check_that_ran_to_its_end_is_over_once_none_has_followed_it() {
        let client = client();
        let wait = wait_in_background(&client, Duration::from_secs(60));

        client
            .flycheck
            .send_modify(|flycheck| flycheck.begin(CHECK));
        tokio::time::sleep(GRACE * 4).await;
        assert!(!wait.is_finished());

        let ended = Instant::now();
        client
            .flycheck
            .send_modify(|flycheck| flycheck.end(CHECK, Instant::now()));
        assert!(wait.await.unwrap());
        assert_eq!(Instant::now(), ended + RESTART);
    }

    /// rust-analyzer got round to the request late: the check that was running
    /// ends, cancelled, long after the request was sent, and the one asked for
    /// begins a moment later.
    #[tokio::test(start_paused = true)]
    async fn a_check_cancelled_late_is_not_taken_for_one_that_ran_to_its_end() {
        let client = client();
        let wait = wait_in_background(&client, Duration::from_secs(60));

        client
            .flycheck
            .send_modify(|flycheck| flycheck.begin(CHECK));
        tokio::time::sleep(GRACE + Duration::from_millis(200)).await;
        client
            .flycheck
            .send_modify(|flycheck| flycheck.end(CHECK, Instant::now()));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            !wait.is_finished(),
            "the end of the cancelled check was taken for the end of the one asked for"
        );
        client
            .flycheck
            .send_modify(|flycheck| flycheck.begin(CHECK));

        tokio::time::sleep(GRACE * 4).await;
        assert!(!wait.is_finished(), "the check asked for is still running");

        let ended = Instant::now();
        client
            .flycheck
            .send_modify(|flycheck| flycheck.end(CHECK, Instant::now()));
        assert!(wait.await.unwrap());
        assert_eq!(Instant::now(), ended + RESTART);
    }

    #[tokio::test(start_paused = true)]
    async fn a_check_that_ends_right_away_is_only_over_once_no_other_can_follow() {
        let client = client();
        let asked = Instant::now();
        let wait = wait_in_background(&client, Duration::from_secs(60));

        client
            .flycheck
            .send_modify(|flycheck| flycheck.begin(CHECK));
        client
            .flycheck
            .send_modify(|flycheck| flycheck.end(CHECK, Instant::now()));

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
        client
            .flycheck
            .send_modify(|flycheck| flycheck.end(CHECK, Instant::now()));
        tokio::time::sleep(GRACE / 2).await;
        client
            .flycheck
            .send_modify(|flycheck| flycheck.begin(CHECK));

        tokio::time::sleep(GRACE * 4).await;
        assert!(!wait.is_finished(), "the second check is still running");

        client
            .flycheck
            .send_modify(|flycheck| flycheck.end(CHECK, Instant::now()));
        assert!(wait.await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn a_reason_to_check_that_comes_up_during_the_wait_puts_its_end_off() {
        let client = client();
        let wait = wait_in_background(&client, Duration::from_secs(60));
        client
            .flycheck
            .send_modify(|flycheck| flycheck.begin(CHECK));
        tokio::time::sleep(GRACE * 4).await;

        // rust-analyzer will end this check and begin another: a second
        // request, or the end of a load.
        let stirred = Instant::now();
        client
            .flycheck
            .send_modify(|flycheck| flycheck.stir(stirred));
        client
            .flycheck
            .send_modify(|flycheck| flycheck.end(CHECK, Instant::now()));

        assert!(wait.await.unwrap());
        assert_eq!(Instant::now(), stirred + GRACE);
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
    fn only_a_report_with_the_compiler_s_half_counts_as_complete() {
        assert!(Coverage::Checked.is_complete());
        assert!(Coverage::Checked.note().is_none());
        for partial in [
            // Nothing more is coming, and still the compiler was not heard.
            Coverage::ChecksOff,
            Coverage::StillLoading,
            Coverage::CheckRunning,
            Coverage::NoCheck,
            Coverage::PackageChecksOnly,
        ] {
            assert!(!partial.is_complete(), "{partial:?}");
            assert!(partial.note().is_some(), "{partial:?}");
        }
    }
}
