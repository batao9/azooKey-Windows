use super::{
    current_or_next_request_id, Candidates, ClauseSnapshotOperation, IPCService,
    INPUT_STYLE_DIRECT, INPUT_STYLE_ROMAN2KANA, UI_RPC_DEADLINE,
};
use std::{
    error::Error as StdError,
    fmt,
    future::Future,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::time;

#[derive(Debug)]
pub(super) struct ServerRecoveryState {
    pub(super) pending: AtomicBool,
    pub(super) generation: AtomicU64,
    pub(super) restart_completed_generation: AtomicU64,
    pub(super) restart_request_in_flight: AtomicBool,
    pub(super) input_ledger: Mutex<InputLedger>,
    pub(super) context_epoch: AtomicU64,
}

impl Default for ServerRecoveryState {
    fn default() -> Self {
        Self {
            pending: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            restart_completed_generation: AtomicU64::new(0),
            restart_request_in_flight: AtomicBool::new(false),
            context_epoch: AtomicU64::new(0),
            input_ledger: Mutex::new(InputLedger {
                operations: Vec::new(),
                complete: true,
            }),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct InputLedger {
    pub(super) operations: Vec<CompositionOperation>,
    pub(super) complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CompositionOperation {
    Append { text: String, input_style: i32 },
    Remove,
    MoveCursor(i32),
    Shrink(i32),
    Snapshot(ClauseSnapshotOperation),
}

fn ledger_requires_clause_reconciliation(ledger: &InputLedger) -> bool {
    ledger.operations.iter().any(|operation| {
        matches!(
            operation,
            CompositionOperation::MoveCursor(_)
                | CompositionOperation::Shrink(_)
                | CompositionOperation::Snapshot(_)
        )
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecoveredComposition {
    pub(crate) candidates: Candidates,
}

#[derive(Debug, Clone)]
pub(crate) struct InputLedgerSnapshot(pub(super) InputLedger);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IpcDeadlineExceeded {
    pub(super) operation: &'static str,
    pub(super) deadline: Duration,
}

impl fmt::Display for IpcDeadlineExceeded {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} exceeded IPC deadline of {:?}",
            self.operation, self.deadline
        )
    }
}

impl StdError for IpcDeadlineExceeded {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IpcRecoveryPending {
    details: String,
}

impl fmt::Display for IpcRecoveryPending {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "IPC recovery is still pending: {}", self.details)
    }
}

impl StdError for IpcRecoveryPending {}

pub(crate) fn is_ipc_deadline(error: &anyhow::Error) -> bool {
    error.downcast_ref::<IpcDeadlineExceeded>().is_some()
        || error
            .downcast_ref::<tonic::Status>()
            .is_some_and(|status| status.code() == tonic::Code::DeadlineExceeded)
        // Tonic 0.12 reports its local request timeout as Cancelled, retaining
        // TimeoutExpired in the source chain. It is still an ambiguous deadline,
        // not a cancellation that can safely use immediate mutation replay.
        || error.chain().any(|cause| cause.is::<tonic::TimeoutExpired>())
}

pub(crate) fn is_non_destructive_ipc_error(error: &anyhow::Error) -> bool {
    requires_ipc_recovery(error)
        || error.downcast_ref::<tonic::Status>().is_some_and(|status| {
            matches!(
                status.code(),
                tonic::Code::InvalidArgument
                    | tonic::Code::PermissionDenied
                    | tonic::Code::OutOfRange
                    | tonic::Code::FailedPrecondition
            )
        })
}

pub(crate) fn is_ipc_permission_denied(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<tonic::Status>()
        .is_some_and(|status| status.code() == tonic::Code::PermissionDenied)
}

pub(crate) fn requires_ipc_recovery(error: &anyhow::Error) -> bool {
    is_ipc_deadline(error) || error.downcast_ref::<IpcRecoveryPending>().is_some()
}

pub(super) fn preserve_recovery_error(error: anyhow::Error) -> anyhow::Error {
    if is_non_destructive_ipc_error(&error) {
        error
    } else {
        IpcRecoveryPending {
            details: format!("{error:#}"),
        }
        .into()
    }
}

pub(super) async fn await_rpc_with_deadline<T, F>(
    operation: &'static str,
    deadline: Duration,
    future: F,
) -> anyhow::Result<T>
where
    F: Future<Output = Result<T, tonic::Status>>,
{
    match time::timeout(deadline, future).await {
        Ok(result) => result.map_err(Into::into),
        Err(_) => Err(IpcDeadlineExceeded {
            operation,
            deadline,
        }
        .into()),
    }
}

pub(super) fn recovery_generation_is_current(expected: u64, current: u64) -> bool {
    expected == current
}

pub(super) fn restart_generation_ready(required: u64, completed: u64) -> bool {
    required != 0 && completed >= required
}

pub(super) fn restart_request_needed(pending: bool, ready: bool, in_flight: bool) -> bool {
    pending && !ready && !in_flight
}

pub(super) fn append_input_segment(ledger: &mut InputLedger, text: &str, input_style: i32) {
    if !ledger.complete || text.is_empty() {
        return;
    }
    ledger.operations.push(CompositionOperation::Append {
        text: text.to_string(),
        input_style,
    });
}

pub(super) fn pop_input_segment_character(ledger: &mut InputLedger) {
    if ledger.complete {
        ledger.operations.push(CompositionOperation::Remove);
    }
}

pub(super) fn move_input_cursor(ledger: &mut InputLedger, offset: i32) {
    if ledger.complete && offset != 0 {
        ledger
            .operations
            .push(CompositionOperation::MoveCursor(offset));
    }
}

#[cfg(test)]
pub(super) fn mark_input_ledger_incomplete(ledger: &mut InputLedger) {
    ledger.operations.clear();
    ledger.complete = false;
}

pub(super) fn fallback_input_ledger(raw_input: &str, raw_hiragana: &str) -> InputLedger {
    let (text, input_style) = if raw_input.is_empty() {
        (raw_hiragana, INPUT_STYLE_DIRECT)
    } else {
        // raw_hiragana may still contain an incomplete roman2kana sequence such as
        // `k`. Replaying raw_input preserves that converter buffer, while kana in
        // raw_input is also accepted by the roman2kana input path.
        (raw_input, INPUT_STYLE_ROMAN2KANA)
    };

    InputLedger {
        operations: if text.is_empty() {
            Vec::new()
        } else {
            vec![CompositionOperation::Append {
                text: text.to_string(),
                input_style,
            }]
        },
        complete: true,
    }
}

#[derive(Debug)]
pub(super) enum NonIdempotentEditAttempt<T> {
    Completed(T),
    ReconnectAndRefresh(anyhow::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NonIdempotentEditRecovery {
    None,
    RetriedAfterReconstruction,
}

impl NonIdempotentEditRecovery {
    pub(super) fn log_value(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::RetriedAfterReconstruction => "retry_after_reconstruction",
        }
    }
}

impl IPCService {
    pub(super) fn reconnect(&mut self) -> anyhow::Result<()> {
        // A new server-assigned transport identity cannot refresh the old
        // composition. Only a complete edit ledger is trustworthy for replay.
        let ledger = self.input_ledger_snapshot().0;
        if !ledger.complete || ledger_requires_clause_reconciliation(&ledger) {
            // Successful clause edits can invalidate the relative ledger. The
            // existing recovery path rebuilds from the client's current raw
            // input and reconciles clause caches before replaying deferred input.
            self.require_server_recovery("reconnect_incomplete_ledger");
            return Err(self.recovery_pending_error());
        }
        self.reconnect_transport()?;
        self.send_replace_composition(&ledger, current_or_next_request_id())
            .map_err(|error| self.defer_failed_reconnect("reconnect_composition", error))?;
        self.server_reset_recovered = false;
        Ok(())
    }

    pub(super) fn reconnect_transport(&mut self) -> anyhow::Result<()> {
        self.transport.retire();
        self.connector.clone().reconnect_server(self)
    }

    pub(super) fn defer_failed_reconnect(
        &self,
        operation: &'static str,
        error: anyhow::Error,
    ) -> anyhow::Error {
        if Self::should_reconnect_rpc_error(&error) {
            // The immediate recovery attempt also failed. Keep the acknowledged
            // ledger and let the action layer queue the failed edit; a raw
            // transport error would otherwise abort and erase the local preedit.
            if !self.recovery_pending() {
                self.require_server_recovery(operation);
            }
            preserve_recovery_error(error)
        } else {
            error
        }
    }

    pub(super) fn mark_server_recovery_required(
        recovery: &Arc<ServerRecoveryState>,
        operation: &'static str,
    ) {
        Self::mark_recovery_pending(recovery);
        Self::request_server_restart(recovery, operation);
    }

    pub(super) fn mark_recovery_pending(recovery: &ServerRecoveryState) {
        recovery.generation.fetch_add(1, Ordering::AcqRel);
        recovery.pending.store(true, Ordering::Release);
    }

    pub(super) fn request_server_restart(
        recovery: &Arc<ServerRecoveryState>,
        operation: &'static str,
    ) {
        if recovery
            .restart_request_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let generation = recovery.generation.load(Ordering::Acquire);
        let recovery = recovery.clone();
        std::thread::spawn(move || {
            match crate::launcher_control::request_restart() {
                Ok(()) => {
                    recovery
                        .restart_completed_generation
                        .fetch_max(generation, Ordering::AcqRel);
                    tracing::warn!(
                        operation,
                        generation,
                        "Launcher completed azookey server restart"
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        ?error,
                        operation,
                        generation,
                        "Failed to request azookey server restart; next input will retry"
                    );
                }
            }
            recovery
                .restart_request_in_flight
                .store(false, Ordering::Release);
        });
    }

    pub(crate) fn recovery_pending(&self) -> bool {
        self.recovery.pending.load(Ordering::Acquire)
    }

    pub(crate) fn ensure_server_restart_requested(&self) {
        if restart_request_needed(
            self.recovery_pending(),
            self.recovery_restart_ready(),
            self.recovery
                .restart_request_in_flight
                .load(Ordering::Acquire),
        ) {
            Self::request_server_restart(&self.recovery, "recovery_retry");
        }
    }

    pub(crate) fn require_server_recovery(&self, operation: &'static str) {
        Self::mark_server_recovery_required(&self.recovery, operation);
    }

    pub(crate) fn recovery_restart_ready(&self) -> bool {
        let generation = self.recovery.generation.load(Ordering::Acquire);
        restart_generation_ready(
            generation,
            self.recovery
                .restart_completed_generation
                .load(Ordering::Acquire),
        )
    }

    pub(crate) fn recovery_pending_error(&self) -> anyhow::Error {
        IpcRecoveryPending {
            details: "waiting for launcher to complete server restart".to_string(),
        }
        .into()
    }

    pub(super) fn record_successful_append(&self, text: &str, input_style: i32) {
        let Ok(mut ledger) = self.recovery.input_ledger.lock() else {
            return;
        };
        append_input_segment(&mut ledger, text, input_style);
    }

    pub(super) fn record_successful_remove(&self) {
        let Ok(mut ledger) = self.recovery.input_ledger.lock() else {
            return;
        };
        pop_input_segment_character(&mut ledger);
    }

    pub(super) fn record_successful_move(&self, offset: i32) {
        if offset == 0 {
            return;
        }
        if let Ok(mut ledger) = self.recovery.input_ledger.lock() {
            move_input_cursor(&mut ledger, offset);
        }
    }

    pub(super) fn record_clause_operation(&self, operation: CompositionOperation) {
        if let Ok(mut ledger) = self.recovery.input_ledger.lock() {
            if ledger.complete {
                ledger.operations.push(operation);
            }
        }
    }

    pub(super) fn clear_input_ledger(&self) {
        if let Ok(mut ledger) = self.recovery.input_ledger.lock() {
            ledger.operations.clear();
            ledger.complete = true;
        }
    }

    pub(crate) fn discard_input_ledger(&self) {
        self.clear_input_ledger();
    }

    #[cfg(test)]
    pub(super) fn invalidate_input_ledger(&self) {
        if let Ok(mut ledger) = self.recovery.input_ledger.lock() {
            mark_input_ledger_incomplete(&mut ledger);
        }
    }

    pub(crate) fn input_ledger_snapshot(&self) -> InputLedgerSnapshot {
        let ledger = self
            .recovery
            .input_ledger
            .lock()
            .map(|ledger| ledger.clone())
            .unwrap_or_default();
        InputLedgerSnapshot(ledger)
    }

    pub(crate) fn restore_input_ledger(&self, snapshot: InputLedgerSnapshot) {
        if let Ok(mut ledger) = self.recovery.input_ledger.lock() {
            *ledger = snapshot.0;
        }
    }

    pub(crate) fn replace_input_ledger_direct(&self, text: &str) {
        if let Ok(mut ledger) = self.recovery.input_ledger.lock() {
            ledger.operations = if text.is_empty() {
                Vec::new()
            } else {
                vec![CompositionOperation::Append {
                    text: text.to_string(),
                    input_style: INPUT_STYLE_DIRECT,
                }]
            };
            ledger.complete = true;
        }
    }

    pub(super) fn block_on_server_rpc<T, F>(
        runtime: &tokio::runtime::Runtime,
        recovery: &Arc<ServerRecoveryState>,
        operation: &'static str,
        deadline: Duration,
        future: F,
    ) -> anyhow::Result<T>
    where
        F: Future<Output = Result<T, tonic::Status>>,
    {
        let result = runtime.block_on(await_rpc_with_deadline(operation, deadline, future));
        if result.as_ref().is_err_and(is_ipc_deadline) {
            Self::mark_server_recovery_required(recovery, operation);
        }
        result
    }

    pub(super) fn block_on_window_rpc<T, F>(
        runtime: &tokio::runtime::Runtime,
        operation: &'static str,
        future: F,
    ) -> anyhow::Result<T>
    where
        F: Future<Output = Result<T, tonic::Status>>,
    {
        runtime.block_on(await_rpc_with_deadline(operation, UI_RPC_DEADLINE, future))
    }

    pub(super) fn observe_server_session(&mut self, operation: &str, server_session_id: u64) {
        if server_session_id == 0 {
            return;
        }

        if Self::server_session_changed(self.server_session_id, server_session_id) {
            if let Some(previous_session_id) = self.server_session_id {
                self.server_reset_recovered = true;
                tracing::warn!(
                    operation = operation,
                    previous_session_id = previous_session_id,
                    server_session_id = server_session_id,
                    "Detected azookey server session change"
                );
            }
        }

        self.server_session_id = Some(server_session_id);
    }

    #[inline]
    pub(super) fn server_session_changed(
        previous_session_id: Option<u64>,
        server_session_id: u64,
    ) -> bool {
        server_session_id != 0
            && previous_session_id.is_some_and(|previous| previous != server_session_id)
    }

    pub(crate) fn take_server_reset_recovered(&mut self) -> bool {
        let recovered = self.server_reset_recovered;
        self.server_reset_recovered = false;
        recovered
    }

    pub(super) fn run_rpc_with_reconnect<T>(
        &mut self,
        operation: &'static str,
        mut send: impl FnMut(&mut Self) -> anyhow::Result<T>,
    ) -> anyhow::Result<(T, bool)> {
        match send(self) {
            Ok(value) => Ok((value, false)),
            Err(first_error) => {
                if !Self::should_reconnect_rpc_error(&first_error) {
                    tracing::warn!(
                        "{operation} failed with non-reconnectable error: {first_error:?}"
                    );
                    return Err(first_error);
                }

                tracing::warn!(
                    "{operation} first attempt failed, reconnecting IPC once: {first_error:?}"
                );

                let reconnect = if matches!(operation, "clear_text" | "start_reconversion") {
                    self.reconnect_transport()
                } else {
                    self.reconnect()
                };
                match reconnect {
                    Ok(()) => {
                        tracing::info!("{operation} IPC reconnect succeeded, retrying request");
                    }
                    Err(reconnect_error) => {
                        tracing::error!("{operation} IPC reconnect failed: {reconnect_error:?}");
                        return Err(reconnect_error);
                    }
                }

                match send(self) {
                    Ok(value) => Ok((value, true)),
                    Err(retry_error) => {
                        tracing::error!(
                            "{operation} retry failed after IPC reconnect: {retry_error:?}"
                        );
                        Err(self.defer_failed_reconnect(operation, retry_error))
                    }
                }
            }
        }
    }

    pub(super) fn classify_non_idempotent_edit_attempt<T>(
        operation: &str,
        first_result: anyhow::Result<T>,
    ) -> anyhow::Result<NonIdempotentEditAttempt<T>> {
        match first_result {
            Ok(value) => Ok(NonIdempotentEditAttempt::Completed(value)),
            Err(first_error) => {
                if !Self::should_reconnect_rpc_error(&first_error) {
                    tracing::warn!(
                        "{operation} failed with non-reconnectable error: {first_error:?}"
                    );
                    return Err(first_error);
                }

                tracing::warn!(
                    "{operation} first attempt failed, reconstructing composition before retry: {first_error:?}"
                );
                Ok(NonIdempotentEditAttempt::ReconnectAndRefresh(first_error))
            }
        }
    }

    #[inline]
    pub(super) fn prepare_future_clauses_reconnect_state_is_valid(
        previous_candidates: &Candidates,
        refreshed_candidates: &Candidates,
    ) -> bool {
        !refreshed_candidates.is_empty_composition()
            && previous_candidates.has_same_composition(refreshed_candidates)
    }

    pub(super) fn run_non_idempotent_edit_with_reconnect<T>(
        &mut self,
        operation: &'static str,
        mut send: impl FnMut(&mut Self) -> anyhow::Result<T>,
    ) -> anyhow::Result<(T, NonIdempotentEditRecovery)> {
        match Self::classify_non_idempotent_edit_attempt(operation, send(self))? {
            NonIdempotentEditAttempt::Completed(value) => {
                Ok((value, NonIdempotentEditRecovery::None))
            }
            NonIdempotentEditAttempt::ReconnectAndRefresh(first_error) => {
                match self.reconnect() {
                    Ok(()) => {
                        tracing::info!(
                            "{operation} IPC reconnect reconstructed the acknowledged composition"
                        );
                    }
                    Err(reconnect_error) => {
                        tracing::error!(
                            "{operation} IPC reconnect failed after first error {first_error:?}: {reconnect_error:?}"
                        );
                        return Err(reconnect_error);
                    }
                }

                // ReplaceComposition rebuilt the acknowledged pre-edit ledger,
                // so replay exactly once even if the old transport applied it.
                Ok((
                    send(self).map_err(|error| self.defer_failed_reconnect(operation, error))?,
                    NonIdempotentEditRecovery::RetriedAfterReconstruction,
                ))
            }
        }
    }

    pub(super) fn should_reconnect_rpc_error(error: &anyhow::Error) -> bool {
        if requires_ipc_recovery(error) {
            // A timeout may still apply the operation, while a typed pending
            // error means launcher-driven reconstruction is already required.
            // Neither is safe to replace with an immediate reconnect result.
            return false;
        }
        let Some(status) = error.downcast_ref::<tonic::Status>() else {
            return true;
        };

        matches!(
            status.code(),
            tonic::Code::Aborted
                | tonic::Code::Cancelled
                | tonic::Code::DataLoss
                | tonic::Code::Internal
                | tonic::Code::Unavailable
                | tonic::Code::Unknown
        )
    }

    pub(crate) fn recover_composition_if_needed(
        &mut self,
        raw_input: &str,
        raw_hiragana: &str,
    ) -> anyhow::Result<Option<RecoveredComposition>> {
        if !self.recovery.pending.load(Ordering::Acquire) {
            return Ok(None);
        }
        if !self.recovery_restart_ready() {
            return Err(self.recovery_pending_error());
        }

        if !self.connector.can_reconnect_server() {
            return Err(self.recovery_pending_error());
        }

        let recovery_generation = self.recovery.generation.load(Ordering::Acquire);
        let mut input_ledger = self
            .recovery
            .input_ledger
            .lock()
            .ok()
            .filter(|ledger| ledger.complete)
            .map(|ledger| ledger.clone())
            .unwrap_or_else(|| fallback_input_ledger(raw_input, raw_hiragana));

        if ledger_requires_clause_reconciliation(&input_ledger) {
            // Reconstruction issues fresh learning IDs. The caller rebuilds its
            // clause caches as one whole remainder, so discard the old server
            // snapshots too and align its caret with that full-remainder view.
            input_ledger.operations.push(CompositionOperation::Snapshot(
                ClauseSnapshotOperation::Clear,
            ));
            input_ledger
                .operations
                .push(CompositionOperation::MoveCursor(i32::MAX));
        }

        self.reconnect_transport()
            .map_err(preserve_recovery_error)?;
        let candidates = self
            .send_replace_composition(&input_ledger, current_or_next_request_id())
            .map_err(preserve_recovery_error)?;

        if !self.recovery_restart_ready() {
            return Err(self.recovery_pending_error());
        }

        // A second timeout may have started while this reconstruction was in
        // progress. Only the generation that we rebuilt is allowed to clear the
        // recovery flag; late results from an older generation are ignored.
        if recovery_generation_is_current(
            recovery_generation,
            self.recovery.generation.load(Ordering::Acquire),
        ) {
            self.recovery.pending.store(false, Ordering::Release);
        }
        self.server_reset_recovered = false;
        Ok(Some(RecoveredComposition { candidates }))
    }
}
