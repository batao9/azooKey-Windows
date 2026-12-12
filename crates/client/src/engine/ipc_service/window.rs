use super::{client_performance_start, current_or_next_request_id, IPCService, UI_RPC_DEADLINE};
use crate::engine::window_state::{
    CandidateWindowRevision, CandidateWindowUpdate, CandidateWindowUpdateKind,
};
use shared::proto::window_service_client::WindowServiceClient;
use tonic::transport::channel::Channel;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowRpcDelivery {
    Sent,
    SentWithRevision(CandidateWindowRevision),
    SkippedUnavailable,
}

impl WindowRpcDelivery {
    pub(crate) fn was_sent(self) -> bool {
        matches!(self, Self::Sent | Self::SentWithRevision(_))
    }

    pub(crate) fn candidate_revision(self) -> Option<CandidateWindowRevision> {
        match self {
            Self::SentWithRevision(revision) => Some(revision),
            _ => None,
        }
    }

    fn log_status(self) -> &'static str {
        match self {
            Self::Sent | Self::SentWithRevision(_) => "success",
            Self::SkippedUnavailable => "skipped_unavailable",
        }
    }
}

enum WindowUpdateAttempt {
    Applied(WindowRpcDelivery),
    FullStateRequired,
    LegacyRequired,
    Unavailable,
}

// implement methods to interact with candidate window server
impl IPCService {
    pub(crate) fn listen_for_clicks(
        &self,
        revision: CandidateWindowRevision,
        post: impl Fn(i32) -> bool + Send + 'static,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let mut client = self.window_client.clone()?;
        Some(self.runtime.spawn(async move {
            let mut query = shared::proto::WaitCandidateClickRequest {
                server_session_id: revision.server_session_id,
                candidate_revision: revision.candidate_revision,
                after_sequence: 0,
            };
            while let Ok(response) = client.wait_candidate_click(query).await {
                let click = response.into_inner();
                if click.index < 0 || click.sequence <= query.after_sequence || !post(click.index) {
                    break;
                }
                query.after_sequence = click.sequence;
            }
        }))
    }

    fn ensure_window_client(
        &mut self,
        operation: &str,
    ) -> Option<&mut WindowServiceClient<Channel>> {
        if self.window_client.is_none() {
            let ui_channel = self
                .connector
                .connect_window(self.runtime.as_ref(), operation)?;
            self.window_client = Some(WindowServiceClient::new(ui_channel));
            self.window_sync_supported = None;
        }

        self.window_client.as_mut()
    }

    fn with_window_client_delivery(
        &mut self,
        operation: &str,
        send: impl FnOnce(
            &tokio::runtime::Runtime,
            &mut WindowServiceClient<Channel>,
        ) -> anyhow::Result<()>,
    ) -> anyhow::Result<WindowRpcDelivery> {
        self.with_window_client_response(operation, send)
            .map(|response| {
                if response.is_some() {
                    WindowRpcDelivery::Sent
                } else {
                    WindowRpcDelivery::SkippedUnavailable
                }
            })
    }

    fn with_window_client_response<T>(
        &mut self,
        operation: &str,
        send: impl FnOnce(
            &tokio::runtime::Runtime,
            &mut WindowServiceClient<Channel>,
        ) -> anyhow::Result<T>,
    ) -> anyhow::Result<Option<T>> {
        let runtime = self.runtime.clone();
        let Some(window_client) = self.ensure_window_client(operation) else {
            return Ok(None);
        };

        let result = send(runtime.as_ref(), window_client);
        if result.is_err() {
            self.window_client = None;
            self.window_sync_supported = None;
        }
        result.map(Some)
    }

    fn with_window_client(
        &mut self,
        operation: &str,
        send: impl FnOnce(
            &tokio::runtime::Runtime,
            &mut WindowServiceClient<Channel>,
        ) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        self.with_window_client_delivery(operation, send)
            .map(|_| ())
    }

    fn ignore_window_rpc_error(operation: &str, result: anyhow::Result<()>) -> anyhow::Result<()> {
        if let Err(error) = result {
            tracing::warn!(
                ?error,
                operation,
                "Candidate window IPC request failed; continuing without UI connection"
            );
        }

        Ok(())
    }

    fn ignore_window_rpc_delivery_error(
        operation: &str,
        result: anyhow::Result<WindowRpcDelivery>,
    ) -> anyhow::Result<WindowRpcDelivery> {
        match result {
            Ok(delivery) => Ok(delivery),
            Err(error) => {
                tracing::warn!(
                    ?error,
                    operation,
                    "Candidate window IPC request failed; continuing without UI connection"
                );
                Ok(WindowRpcDelivery::SkippedUnavailable)
            }
        }
    }

    #[tracing::instrument]
    pub fn show_window(&mut self) -> anyhow::Result<()> {
        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        let result: anyhow::Result<()> = {
            let mut request = tonic::Request::new(shared::proto::EmptyResponse {});
            request.set_timeout(UI_RPC_DEADLINE);
            self.with_window_client("ui_show_window", |runtime, window_client| {
                Self::block_on_window_rpc(
                    runtime,
                    "ui_show_window",
                    window_client.show_window(request),
                )?;
                Ok(())
            })
        };
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "ui_show_window",
            "rpc_total",
            || match &result {
                Ok(()) => "status=success".to_string(),
                Err(error) => format!("status=error;error={error:?}"),
            },
        );
        Self::ignore_window_rpc_error("ui_show_window", result)
    }

    #[tracing::instrument]
    pub fn hide_window(&mut self) -> anyhow::Result<()> {
        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        let result: anyhow::Result<()> = {
            let mut request = tonic::Request::new(shared::proto::EmptyResponse {});
            request.set_timeout(UI_RPC_DEADLINE);
            self.with_window_client("ui_hide_window", |runtime, window_client| {
                Self::block_on_window_rpc(
                    runtime,
                    "ui_hide_window",
                    window_client.hide_window(request),
                )?;
                Ok(())
            })
        };
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "ui_hide_window",
            "rpc_total",
            || match &result {
                Ok(()) => "status=success".to_string(),
                Err(error) => format!("status=error;error={error:?}"),
            },
        );
        Self::ignore_window_rpc_error("ui_hide_window", result)
    }

    #[tracing::instrument]
    pub fn set_window_position(
        &mut self,
        top: i32,
        left: i32,
        bottom: i32,
        right: i32,
    ) -> anyhow::Result<()> {
        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        let result: anyhow::Result<()> = {
            let mut request = tonic::Request::new(shared::proto::SetPositionRequest {
                position: Some(shared::proto::WindowPosition {
                    top,
                    left,
                    bottom,
                    right,
                }),
            });
            request.set_timeout(UI_RPC_DEADLINE);
            self.with_window_client("ui_set_window_position", |runtime, window_client| {
                Self::block_on_window_rpc(
                    runtime,
                    "ui_set_window_position",
                    window_client.set_window_position(request),
                )?;
                Ok(())
            })
        };
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "ui_set_window_position",
            "rpc_total",
            || match &result {
                Ok(()) => {
                    format!("status=success;top={top};left={left};bottom={bottom};right={right}")
                }
                Err(error) => format!(
                    "status=error;top={top};left={left};bottom={bottom};right={right};error={error:?}"
                ),
            },
        );
        Self::ignore_window_rpc_error("ui_set_window_position", result)
    }

    #[tracing::instrument]
    pub fn set_candidates(&mut self, candidates: Vec<String>) -> anyhow::Result<()> {
        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        let candidate_count = performance_start.map(|_| candidates.len());
        let result: anyhow::Result<()> = {
            let mut request =
                tonic::Request::new(shared::proto::SetCandidateRequest { candidates });
            request.set_timeout(UI_RPC_DEADLINE);
            self.with_window_client("ui_set_candidates", |runtime, window_client| {
                Self::block_on_window_rpc(
                    runtime,
                    "ui_set_candidates",
                    window_client.set_candidate(request),
                )?;
                Ok(())
            })
        };
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "ui_set_candidates",
            "rpc_total",
            || {
                let candidate_count = candidate_count.unwrap_or_default();
                match &result {
                    Ok(()) => format!("status=success;candidate_count={candidate_count}"),
                    Err(error) => {
                        format!("status=error;candidate_count={candidate_count};error={error:?}")
                    }
                }
            },
        );
        Self::ignore_window_rpc_error("ui_set_candidates", result)
    }

    #[tracing::instrument]
    pub fn set_selection(&mut self, index: i32) -> anyhow::Result<()> {
        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        let result: anyhow::Result<()> = {
            let mut request = tonic::Request::new(shared::proto::SetSelectionRequest { index });
            request.set_timeout(UI_RPC_DEADLINE);
            self.with_window_client("ui_set_selection", |runtime, window_client| {
                Self::block_on_window_rpc(
                    runtime,
                    "ui_set_selection",
                    window_client.set_selection(request),
                )?;
                Ok(())
            })
        };
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "ui_set_selection",
            "rpc_total",
            || match &result {
                Ok(()) => format!("status=success;index={index}"),
                Err(error) => format!("status=error;index={index};error={error:?}"),
            },
        );
        Self::ignore_window_rpc_error("ui_set_selection", result)
    }

    #[tracing::instrument]
    pub fn set_input_mode(&mut self, mode: &str) -> anyhow::Result<()> {
        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        let result: anyhow::Result<()> = {
            let mut request = tonic::Request::new(shared::proto::SetInputModeRequest {
                mode: mode.to_string(),
            });
            request.set_timeout(UI_RPC_DEADLINE);
            self.with_window_client("ui_set_input_mode", |runtime, window_client| {
                Self::block_on_window_rpc(
                    runtime,
                    "ui_set_input_mode",
                    window_client.set_input_mode(request),
                )?;
                Ok(())
            })
        };
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "ui_set_input_mode",
            "rpc_total",
            || match &result {
                Ok(()) => format!("status=success;mode={mode}"),
                Err(error) => format!("status=error;mode={mode};error={error:?}"),
            },
        );
        Self::ignore_window_rpc_error("ui_set_input_mode", result)
    }

    #[tracing::instrument(skip(candidates))]
    pub(crate) fn update_candidate_window(
        &mut self,
        visible: Option<bool>,
        position: Option<shared::proto::WindowPosition>,
        candidates: Option<&[String]>,
        selected_index: Option<i32>,
        input_mode: Option<&str>,
    ) -> anyhow::Result<WindowRpcDelivery> {
        let clear_reading = visible == Some(false);
        self.update_candidate_window_with_reading(
            visible,
            position,
            candidates,
            selected_index,
            input_mode,
            clear_reading.then_some(""),
            clear_reading.then_some(false),
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(skip(candidates))]
    pub(crate) fn update_candidate_window_with_reading(
        &mut self,
        visible: Option<bool>,
        position: Option<shared::proto::WindowPosition>,
        candidates: Option<&[String]>,
        selected_index: Option<i32>,
        input_mode: Option<&str>,
        reading: Option<&str>,
        candidate_list_visible: Option<bool>,
        reading_vertical_adjustment: Option<i32>,
    ) -> anyhow::Result<WindowRpcDelivery> {
        self.update_candidate_window_scoped(
            CandidateWindowUpdate {
                visible,
                position,
                candidates,
                selected_index,
                input_mode,
                reading,
                candidate_list_visible,
                reading_vertical_adjustment,
            },
            CandidateWindowUpdateKind::Unconditional,
            || true,
            || None,
        )
    }

    fn send_window_update(
        &mut self,
        update: shared::proto::UpdateCandidateWindowRequest,
        expected: Option<CandidateWindowRevision>,
    ) -> anyhow::Result<WindowUpdateAttempt> {
        let legacy = self.window_sync_supported == Some(false);
        if legacy && expected.is_some() {
            return Ok(WindowUpdateAttempt::FullStateRequired);
        }
        let response =
            self.with_window_client_response("ui_update_candidate_window", |runtime, client| {
                if legacy {
                    let mut request = tonic::Request::new(update);
                    request.set_timeout(UI_RPC_DEADLINE);
                    Self::block_on_window_rpc(
                        runtime,
                        "ui_update_candidate_window",
                        client.update_candidate_window(request),
                    )?;
                    return Ok(WindowUpdateAttempt::Applied(WindowRpcDelivery::Sent));
                }
                let mut request = tonic::Request::new(shared::proto::SyncCandidateWindowRequest {
                    update: Some(update),
                    expected_server_session_id: expected.map(|revision| revision.server_session_id),
                    expected_candidate_revision: expected
                        .map(|revision| revision.candidate_revision),
                });
                request.set_timeout(UI_RPC_DEADLINE);
                match Self::block_on_window_rpc(
                    runtime,
                    "ui_update_candidate_window",
                    client.sync_candidate_window(request),
                ) {
                    Err(error)
                        if error
                            .downcast_ref::<tonic::Status>()
                            .is_some_and(|status| status.code() == tonic::Code::Unimplemented) =>
                    {
                        // A separate RPC fails before an old UI can apply a delta.
                        Ok(WindowUpdateAttempt::LegacyRequired)
                    }
                    Err(error) => Err(error),
                    Ok(response) => {
                        let response = response.into_inner();
                        if !response.applied {
                            return Ok(WindowUpdateAttempt::FullStateRequired);
                        }
                        let delivery = if response.server_session_id != 0
                            && response.candidate_revision != 0
                        {
                            WindowRpcDelivery::SentWithRevision(CandidateWindowRevision {
                                server_session_id: response.server_session_id,
                                candidate_revision: response.candidate_revision,
                            })
                        } else {
                            WindowRpcDelivery::Sent
                        };
                        Ok(WindowUpdateAttempt::Applied(delivery))
                    }
                }
            })?;
        let Some(response) = response else {
            return Ok(WindowUpdateAttempt::Unavailable);
        };
        if !legacy {
            self.window_sync_supported =
                Some(!matches!(response, WindowUpdateAttempt::LegacyRequired));
        }
        Ok(response)
    }

    /// Only the exceptional path materializes the selection's full repair list.
    /// The scope is rechecked after every fallible/COM prerequisite and before
    /// sending, so focus loss cannot resurrect an old candidate window.
    pub(crate) fn update_candidate_window_scoped(
        &mut self,
        update: CandidateWindowUpdate<'_>,
        kind: CandidateWindowUpdateKind,
        is_current: impl Fn() -> bool,
        mut repair: impl FnMut() -> Option<shared::proto::UpdateCandidateWindowRequest>,
    ) -> anyhow::Result<WindowRpcDelivery> {
        let request_id = current_or_next_request_id();
        let performance_start = client_performance_start();
        if !is_current() {
            return Ok(WindowRpcDelivery::SkippedUnavailable);
        }
        // AppContainer hosts own their candidate UI on the TSF thread, where it
        // can participate in host UI-element negotiation instead of being covered
        // by the shell's higher window band. Desktop apps retain the external UI.
        let native_result = crate::tsf::candidate_ui::update(
            update.visible,
            update.position.as_ref(),
            update.candidates,
            update.selected_index,
            update.reading,
            update.candidate_list_visible,
            update.reading_vertical_adjustment,
        )
        .and_then(|handled| {
            if handled {
                if let Some(mode) = update.input_mode {
                    crate::tsf::candidate_ui::show_input_mode(mode)?;
                }
            }
            Ok(handled)
        });
        let fallback = match native_result {
            Ok(true) => {
                return Ok(if is_current() {
                    WindowRpcDelivery::Sent
                } else {
                    WindowRpcDelivery::SkippedUnavailable
                })
            }
            Ok(false) => None,
            Err(error) => {
                tracing::warn!(
                    ?error,
                    "Native candidate UI update failed; restoring external UI state"
                );
                crate::tsf::candidate_ui::take_fallback_request(update.input_mode)
            }
        };
        let position_present = performance_start.map(|_| update.position.is_some());
        let mut candidate_count = update.candidates.map(<[String]>::len);
        let input_mode_present = performance_start.map(|_| update.input_mode.is_some());
        let reading_present =
            performance_start.map(|_| update.reading.is_some_and(|value| !value.is_empty()));
        let mut repaired = false;
        let mut delta = false;
        let result: anyhow::Result<WindowRpcDelivery> = (|| {
            let expected = if fallback.is_some() {
                None
            } else {
                match kind {
                    CandidateWindowUpdateKind::Unconditional => None,
                    CandidateWindowUpdateKind::Selection(revision) => revision,
                }
            };
            let first = if let Some(fallback) = &fallback {
                fallback.clone()
            } else if matches!(kind, CandidateWindowUpdateKind::Selection(None)) {
                repaired = true;
                let Some(full) = repair() else {
                    return Ok(WindowRpcDelivery::SkippedUnavailable);
                };
                full
            } else {
                update.to_request()
            };
            if !is_current() {
                return Ok(WindowRpcDelivery::SkippedUnavailable);
            }
            candidate_count = first.candidates.as_ref().map(|list| list.candidates.len());
            delta = expected.is_some();
            let attempt = self.send_window_update(first, expected);
            match attempt {
                Ok(WindowUpdateAttempt::Applied(delivery)) => return Ok(delivery),
                Ok(WindowUpdateAttempt::Unavailable) => {
                    return Ok(WindowRpcDelivery::SkippedUnavailable)
                }
                Ok(
                    WindowUpdateAttempt::LegacyRequired | WindowUpdateAttempt::FullStateRequired,
                ) => {}
                Err(error) if delta => {
                    tracing::debug!(?error, "Repair candidate UI after failed delta");
                }
                Err(error) => return Err(error),
            }
            repaired = true;
            if !is_current() {
                return Ok(WindowRpcDelivery::SkippedUnavailable);
            }
            let full = if let Some(fallback) = &fallback {
                Some(fallback.clone())
            } else if matches!(kind, CandidateWindowUpdateKind::Selection(_)) {
                repair()
            } else {
                Some(update.to_request())
            };
            let Some(full) = full else {
                return Ok(WindowRpcDelivery::SkippedUnavailable);
            };
            if !is_current() {
                return Ok(WindowRpcDelivery::SkippedUnavailable);
            }
            candidate_count = full.candidates.as_ref().map(|list| list.candidates.len());
            match self.send_window_update(full, None)? {
                WindowUpdateAttempt::Applied(delivery) => Ok(delivery),
                _ => Ok(WindowRpcDelivery::SkippedUnavailable),
            }
        })();
        let CandidateWindowUpdate {
            visible,
            selected_index,
            candidate_list_visible,
            reading_vertical_adjustment,
            ..
        } = update;
        self.log_client_performance_from_start(
            performance_start,
            request_id,
            "ui_update_candidate_window",
            "rpc_total",
            || {
                let position_present = position_present.unwrap_or_default();
                let input_mode_present = input_mode_present.unwrap_or_default();
                let reading_present = reading_present.unwrap_or_default();
                match &result {
                    Ok(delivery) => format!(
                        "status={};visible={visible:?};position_present={position_present};candidate_count={candidate_count:?};selected_index={selected_index:?};input_mode_present={input_mode_present};reading_present={reading_present};candidate_list_visible={candidate_list_visible:?};reading_vertical_adjustment={reading_vertical_adjustment:?};delta={delta};repaired={repaired}",
                        delivery.log_status()
                    ),
                    Err(error) => format!(
                        "status=error;visible={visible:?};position_present={position_present};candidate_count={candidate_count:?};selected_index={selected_index:?};input_mode_present={input_mode_present};reading_present={reading_present};candidate_list_visible={candidate_list_visible:?};reading_vertical_adjustment={reading_vertical_adjustment:?};error={error:?}"
                    ),
                }
            },
        );
        Self::ignore_window_rpc_delivery_error("ui_update_candidate_window", result)
    }
}
