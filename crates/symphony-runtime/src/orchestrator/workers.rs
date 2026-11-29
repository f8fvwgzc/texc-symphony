//! Worker lifecycle: runtime info, Codex events, completions (`DOWN`), termination and blocking.

// Modified 2026-10-25: cost accounting per event (audit A4).

use super::*;

impl Orchestrator<'_> {
    pub(crate) fn handle_worker_message(&mut self, message: WorkerMessage) {
        match message {
            WorkerMessage::RuntimeInfo {
                run_id,
                worker_host,
                workspace_path,
            } => {
                let Some((_, entry)) = self.state.running.by_run_mut(run_id) else {
                    return;
                };
                if worker_host.is_some() {
                    entry.worker_host = worker_host;
                }
                entry.workspace_path = Some(workspace_path);
                entry.recorder.runtime_info(
                    entry.worker_host.as_deref(),
                    entry.workspace_path.as_deref(),
                );
                self.notify();
            }
            WorkerMessage::TaskResult { run_id, result } => {
                if let Some(task) = self
                    .state
                    .running
                    .by_run_mut(run_id)
                    .and_then(|(_, entry)| entry.task.as_mut())
                {
                    task.result = Some(result);
                }
            }
            WorkerMessage::Steerable { run_id, can_steer } => {
                if let Some((_, entry)) = self.state.running.by_run_mut(run_id) {
                    entry.can_steer = can_steer;
                }
            }
        }
    }

    /// Delivers an operator message to running task `id` through its inbox (see
    /// [`crate::handle::RuntimeCommand::SendMessage`]). Never blocks and never logs the text.
    pub(crate) fn send_task_message(
        &mut self,
        id: i64,
        text: String,
        interrupt: bool,
    ) -> SendMessageOutcome {
        let issue_id = task_issue_id(id);
        let Some(entry) = self.state.running.get(&issue_id) else {
            return SendMessageOutcome::NotRunning;
        };
        let Some(sender) = entry.task_inbox.as_ref() else {
            // A running entry without an inbox is not a steerable task run.
            return SendMessageOutcome::NotRunning;
        };
        match sender.send(OperatorCommand { text, interrupt }) {
            Ok(()) => {
                tracing::info!(
                    "Delivered an operator message to task issue_id={issue_id} interrupt={interrupt} live={}",
                    entry.can_steer
                );
                SendMessageOutcome::Delivered {
                    live: entry.can_steer,
                }
            }
            // The worker dropped its inbox: the run is winding down.
            Err(_) => SendMessageOutcome::Gone,
        }
    }

    /// `handle_info({:codex_worker_update, ...})` for a running entry of the same run. Returns
    /// the issue the event was integrated into (`None`: the run is not running any more), for
    /// [`Self::enforce_spend_after_event`].
    pub(crate) fn handle_codex_event(&mut self, run_id: u64, event: CodexEvent) -> Option<String> {
        let (issue_id, entry) = self.state.running.by_run_mut(run_id)?;
        let issue_id = issue_id.to_owned();
        let (delta, new_turn) = entry.integrate(&event, Instant::now());
        entry.recorder.event(&event);
        if new_turn {
            entry.recorder.turn();
        }
        let cost_delta = entry.reprice();
        if !delta.is_zero() || cost_delta > 0 {
            entry
                .recorder
                .usage(entry.tokens.totals, entry.cost_micro_usd);
            self.state
                .spend
                .record(&issue_id, delta.processed(), cost_delta, Utc::now());
        }
        self.state.codex_totals.add_tokens(delta);
        self.state.codex_totals.cost_micro_usd = self
            .state
            .codex_totals
            .cost_micro_usd
            .saturating_add(cost_delta);
        if let Some(rate_limits) = event.rate_limits {
            self.state.codex_rate_limits = Some(rate_limits);
        }
        self.notify();
        Some(issue_id)
    }

    pub(crate) fn drain_worker_messages(&mut self) {
        while let Ok(message) = self.worker_rx.try_recv() {
            self.handle_worker_message(message);
        }
    }

    pub(crate) fn drain_codex_events(&mut self, run_id: u64) {
        if let Some(stream) = self.codex_streams.remove(&run_id) {
            let mut rx = stream.into_inner();
            while let Ok(event) = rx.try_recv() {
                self.handle_codex_event(run_id, event);
            }
        }
    }

    /// The `DOWN` handler: maps the completed task to its run, integrates the run's last messages
    /// first (they were sent before it finished), then decides block / continuation / retry.
    pub(crate) fn handle_worker_joined(
        &mut self,
        joined: Result<(tokio::task::Id, WorkerResult), JoinError>,
    ) {
        let (task_id, result) = match joined {
            Ok((id, result)) => (id, result),
            Err(err) => {
                let id = err.id();
                let result = if err.is_panic() {
                    let payload = err.into_panic();
                    let text = payload
                        .downcast_ref::<&str>()
                        .map(|s| (*s).to_owned())
                        .or_else(|| payload.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "panic".to_owned());
                    Err(RunError::Other(format!("worker panicked: {text}")))
                } else {
                    Err(RunError::Cancelled)
                };
                (id, result)
            }
        };
        let Some((issue_id, run_id)) = self.workers.runs.remove(&task_id) else {
            return;
        };
        self.drain_worker_messages();
        self.drain_codex_events(run_id);
        if !self
            .state
            .running
            .get(&issue_id)
            .is_some_and(|entry| entry.run_id == run_id)
        {
            return;
        }
        let Some(entry) = self.state.running.remove(&issue_id) else {
            return;
        };
        self.record_session_completion_totals(&entry);
        let session_id = entry.session_id.clone().unwrap_or_else(|| "n/a".into());
        // Abandon only a run the watchdog actually cancelled: the exit must be `Cancelled` *and*
        // the lease fenced. A run that finished on its own (Ok/Blocked/Failed) while the actor was
        // parked also trips the fence flag at deadline−backstop, but its token was never cancelled
        // and it carries a real outcome — the lease is still ours (we fire before expiry), so
        // record that outcome instead of dropping it and requeuing the task (which would re-run it).
        if matches!(result, Err(RunError::Cancelled)) && self.lease_fenced(&issue_id) {
            self.abandon_fenced_run(&issue_id, entry);
            tracing::warn!(
                "Agent task abandoned for issue_id={issue_id} session_id={session_id}: dispatch \
                 lease fence (actor loop could not renew in time)"
            );
            self.notify();
            return;
        }
        let reason = match &result {
            Ok(()) => "normal".to_owned(),
            Err(err) => error_chain(err),
        };
        self.handle_agent_down(&issue_id, entry, result);
        tracing::info!(
            "Agent task finished for issue_id={issue_id} session_id={session_id} reason={reason}"
        );
        self.notify();
    }

    /// Cleans up a run the watchdog fenced ([`crate::orchestrator::LeaseWatch::fenced`]): its
    /// `Cancelled` exit is not a failure. The workspace is kept (the runner already sealed it to
    /// root) and a task is left `running` for recovery; the lease and claim are dropped so a stale
    /// renewal cannot revive the lease and another replica can take the issue over.
    fn abandon_fenced_run(&mut self, issue_id: &str, mut entry: RunningEntry) {
        self.codex_streams.remove(&entry.run_id);
        entry.recorder.finish(
            RunStatus::Cancelled,
            Some("dispatch lease fence".to_owned()),
        );
        self.drop_lease(issue_id);
        self.state.claimed.remove(issue_id);
        self.state.blocked.remove(issue_id);
        self.remove_retry_entry(issue_id);
    }

    pub(crate) fn handle_agent_down(
        &mut self,
        issue_id: &str,
        mut entry: RunningEntry,
        result: WorkerResult,
    ) {
        let session_id = entry.session_id.clone().unwrap_or_else(|| "n/a".into());
        let outcome_blocker = result.as_ref().err().and_then(RunError::blocker);
        let blocked = entry.is_blocker() || outcome_blocker.is_some();
        if !blocked && let Some(task) = entry.task.clone() {
            // Tasks have no continuation; the outcome goes to the task record, whose retry policy
            // decides whether a failed run runs again.
            let (run_status, task_status, error, failure) = match &result {
                Ok(()) => (RunStatus::Succeeded, TaskStatus::Succeeded, None, None),
                Err(err) => (
                    RunStatus::Failed,
                    TaskStatus::Failed,
                    Some(format!("agent exited: {}", error_chain(err))),
                    Some(match err {
                        RunError::TaskTimeout(_) => TaskFailure::Timeout,
                        _ => TaskFailure::Error,
                    }),
                ),
            };
            entry.recorder.finish(run_status, error.clone());
            match (&result, error) {
                // A provider limit that refused the run before any work is not the task's failure
                // (the issue rule below): queued again without counting an attempt, after the
                // delay an issue waits, so a limit that lasts hours costs one start per
                // `agent.max_retry_backoff_ms` and its dependants keep waiting. A limited run that
                // spent tokens is an `error` failure like any other.
                (Err(err), Some(error))
                    if err.is_rate_limited() && entry.tokens.totals.processed() == 0 =>
                {
                    let delay = retry_delay(1, DelayType::ProviderLimit, &self.settings().agent);
                    tracing::warn!(
                        "Task run hit a provider limit for issue_id={issue_id} issue_identifier={} session_id={session_id} reason={error}; queued again in {}ms without counting an attempt",
                        entry.identifier,
                        delay.as_millis()
                    );
                    // The run did no work: its clone stays for the next one, as a released or
                    // blocked task's does.
                    self.task_release(task.id, task.attempt, &error, delay);
                }
                (_, error) => {
                    tracing::info!(
                        "Task run finished for issue_id={issue_id} session_id={session_id} status={task_status}"
                    );
                    self.task_finish(
                        task.id,
                        task.attempt,
                        task_status,
                        task.result,
                        error,
                        failure,
                    );
                    // Final: the clone is not needed any more (unblocking a failed task clones
                    // again).
                    self.remove_task_workspace(task.id);
                }
            }
            self.release_issue_claim(issue_id);
            return;
        }
        if blocked {
            let fallback = match (&result, outcome_blocker) {
                (_, Some(blocker)) => blocker.message().to_owned(),
                (Ok(()), None) => "agent exited: normal".to_owned(),
                (Err(err), None) => format!("agent exited: {}", error_chain(err)),
            };
            let error = blocker_error(
                entry.last_codex_event,
                entry.last_codex_message.as_ref(),
                &fallback,
            );
            tracing::warn!(
                "Agent task blocked for issue_id={issue_id} issue_identifier={} session_id={session_id}: {error}",
                entry.identifier
            );
            entry
                .recorder
                .finish(RunStatus::Blocked, Some(error.clone()));
            self.block_issue_from_entry(issue_id, entry, error);
            return;
        }
        let meta = RetryMeta {
            identifier: Some(entry.identifier.clone()),
            issue_url: entry.issue.url.clone(),
            error: None,
            worker_host: entry.worker_host.clone(),
            workspace_path: entry.workspace_path.clone(),
            read_failures: 0,
            continuations: entry.continuations,
        };
        match result {
            Ok(()) => {
                tracing::info!(
                    "Agent task completed for issue_id={issue_id} session_id={session_id}; scheduling active-state continuation check"
                );
                entry.recorder.finish(RunStatus::Succeeded, None);
                self.state.completed.insert(issue_id.to_owned());
                let meta = RetryMeta {
                    continuations: entry.continuations.saturating_add(1),
                    ..meta
                };
                self.schedule_issue_retry(issue_id, Some(1), meta, DelayType::Continuation);
            }
            Err(err) => {
                let reason = error_chain(&err);
                let error = format!("agent exited: {reason}");
                entry
                    .recorder
                    .finish(RunStatus::Failed, Some(error.clone()));
                let meta = RetryMeta {
                    error: Some(error),
                    ..meta
                };
                // A run the provider refused before any work is not the agent's failure: the
                // retry keeps its attempt (at least 1, like a continuation: a retry is never 0),
                // so a limit that lasts hours never brings the retry limit closer. A limited run
                // that spent tokens first counts (still at the limit's delay), so a 429 that
                // never lifts cannot re-spend them forever.
                let limited = err.is_rate_limited();
                if limited && entry.tokens.totals.processed() == 0 {
                    tracing::warn!(
                        "Agent task hit a provider limit for issue_id={issue_id} issue_identifier={} session_id={session_id} reason={reason}; waiting without counting a retry",
                        entry.identifier
                    );
                    self.schedule_issue_retry(
                        issue_id,
                        Some(entry.retry_attempt.max(1)),
                        meta,
                        DelayType::ProviderLimit,
                    );
                    return;
                }
                tracing::warn!(
                    "Agent task exited for issue_id={issue_id} session_id={session_id} reason={reason}; scheduling retry"
                );
                let next = next_retry_attempt_from_running(&entry);
                let delay = if limited {
                    DelayType::ProviderLimit
                } else {
                    DelayType::Failure
                };
                self.retry_failed_run(issue_id, next, meta, &entry.issue, delay);
            }
        }
    }

    pub(crate) fn record_session_completion_totals(&mut self, entry: &RunningEntry) {
        let seconds = Instant::now().duration_since(entry.started).as_secs();
        self.state.codex_totals.seconds_running = self
            .state
            .codex_totals
            .seconds_running
            .saturating_add(seconds);
    }

    pub(crate) fn block_issue_from_entry(
        &mut self,
        issue_id: &str,
        entry: RunningEntry,
        error: String,
    ) {
        self.remove_retry_entry(issue_id);
        if let Some(task) = &entry.task {
            // The runner already sealed this workspace to root before the worker exited (see
            // `UidWorkspaceSeal`), so a re-leased uid cannot reach the blocked task's clone; an
            // unblock re-chowns it.
            self.task_finish(
                task.id,
                task.attempt,
                TaskStatus::Blocked,
                None,
                Some(error.clone()),
                None,
            );
        }
        self.state.claimed.insert(issue_id.to_owned());
        self.state.blocked.insert(
            issue_id.to_owned(),
            BlockedEntry {
                identifier: entry.identifier,
                issue: Some(entry.issue),
                worker_host: entry.worker_host,
                workspace_path: entry.workspace_path,
                session_id: entry.session_id,
                error,
                blocked_at: Utc::now(),
                last_codex_message: entry.last_codex_message,
                last_codex_event: entry.last_codex_event,
                last_codex_timestamp: entry.last_codex_timestamp,
            },
        );
    }

    /// Cancels a worker and waits until its future has been dropped: cooperative first (the runner
    /// stops Codex and runs `after_run`), abort after the grace period.
    pub(crate) async fn stop_worker(&self, worker: Option<WorkerHandle>) {
        let Some(WorkerHandle {
            cancel,
            abort,
            mut done,
        }) = worker
        else {
            return;
        };
        cancel.cancel();
        let grace = self.ctx.worker_cancel_grace + CANCEL_MARGIN;
        if tokio::time::timeout(grace, &mut done).await.is_err() {
            tracing::warn!(
                "Agent worker did not stop within {}ms of cancellation; aborting",
                grace.as_millis()
            );
            abort.abort();
            if tokio::time::timeout(ABORT_WAIT, done).await.is_err() {
                tracing::warn!("Aborted agent worker was not dropped in time");
            }
        }
    }

    /// `terminate_running_issue/3`: stops the worker (fully, before any cleanup), optionally removes
    /// the workspace, and releases the claim.
    pub(crate) async fn terminate_running_issue(
        &mut self,
        issue_id: &str,
        cleanup: bool,
        reason: &str,
    ) {
        self.stop_running_issue(issue_id, cleanup, reason, true)
            .await;
    }

    /// Stops a run whose dispatch lease is (or may soon be) another replica's: like
    /// [`Self::terminate_running_issue`] without cleanup, but a task's record is left to the
    /// replica that owns it now.
    pub(crate) async fn abandon_running_issue(&mut self, issue_id: &str, reason: &str) {
        self.stop_running_issue(issue_id, false, reason, false)
            .await;
    }

    async fn stop_running_issue(
        &mut self,
        issue_id: &str,
        cleanup: bool,
        reason: &str,
        release_task: bool,
    ) {
        let Some(mut entry) = self.state.running.remove(issue_id) else {
            self.release_issue_claim(issue_id);
            return;
        };
        self.record_session_completion_totals(&entry);
        self.codex_streams.remove(&entry.run_id);
        self.stop_worker(entry.worker.take()).await;
        entry
            .recorder
            .finish(RunStatus::Cancelled, Some(reason.to_owned()));
        if let Some(task) = entry.task.as_ref().filter(|_| release_task) {
            // Stopped from outside (kill switch, daily budget): queued again. A task that was
            // finished first (cancel, failure) is not running any more and stays as it is.
            self.task_release(task.id, task.attempt, reason, Duration::ZERO);
        }
        if cleanup {
            self.cleanup_issue_workspace(
                Some(&entry.identifier),
                entry.workspace_path.as_deref(),
                entry.worker_host.as_deref(),
            )
            .await;
        }
        self.drop_lease(issue_id);
        self.state.claimed.remove(issue_id);
        self.state.blocked.remove(issue_id);
        self.remove_retry_entry(issue_id);
    }

    pub(crate) async fn stop_all_workers(&mut self) {
        if let Some(timer) = self.state.tick_timer.take() {
            timer.abort();
        }
        for entry in self.state.retry_attempts.values() {
            if let Some(timer) = &entry.timer {
                timer.abort();
            }
        }
        let entries: Vec<RunningEntry> = self.state.running.drain().map(|(_, e)| e).collect();
        let mut recorders = Vec::new();
        let mut stops = Vec::new();
        let tasks: Vec<(i64, u32)> = entries
            .iter()
            .filter_map(|entry| entry.task.as_ref().map(|task| (task.id, task.attempt)))
            .collect();
        for mut entry in entries {
            if let Some(worker) = entry.worker.take() {
                worker.cancel.cancel();
                stops.push(worker);
            }
            recorders.push(entry.recorder);
        }
        futures::future::join_all(stops.into_iter().map(|w| self.stop_worker(Some(w)))).await;
        for mut recorder in recorders {
            recorder.finish(RunStatus::Cancelled, Some("shutdown".into()));
        }
        // A hand-off, not a failure: queued again without using up an attempt (before the
        // lease drops below, through the same ordered writer).
        for (task, attempt) in tasks {
            self.task_release(task, attempt, "shutdown; queued again", Duration::ZERO);
        }
        // Another replica may take the work over now instead of after the lease TTL.
        let held: Vec<String> = self.state.leases.keys().cloned().collect();
        for issue_id in held {
            self.drop_lease(&issue_id);
        }
    }
}
