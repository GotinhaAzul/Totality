//! MiniCPM FC bridge; media actor continues independently of harness batches.

use super::*;

impl OmniTurnProvider {
    /// Bridge actual FC unit boundaries to the ordinary harness's tool batch
    /// checkpoints. The independent actor keeps listening and playing native
    /// speech while the agent is blocked in a tool or permission dialog.
    /// Only committed tool calls end an intermediate model stream; an
    /// ordinary spoken turn/end-of-speech is not a completed harness task.
    pub(super) async fn chat_mini(
        &self,
        request: ChatRequest,
        tx: &mpsc::UnboundedSender<StreamItem>,
        cancel: &CancellationToken,
        state: &mut DriverState,
    ) -> Result<(), ProviderError> {
        if state.closed || cancel.is_cancelled() {
            return Err(if cancel.is_cancelled() {
                cancelled()
            } else {
                failure("MiniCPM live session ended; start another turn.")
            });
        }
        if request.response_schema.is_some() || !request.stop.is_empty() {
            return Err(failure(
                "MiniCPM FC cannot enforce the configured schema or stop sequences.",
            ));
        }
        if request
            .tool_choice
            .as_deref()
            .is_some_and(|c| !matches!(c, "none" | "auto"))
        {
            return Err(failure(
                "MiniCPM FC cannot force a specific tool or tool choice.",
            ));
        }
        let instructions = leading_system(&request.messages)?;
        let tools = if request.tool_choice.as_deref() == Some("none") {
            Vec::new()
        } else {
            request.tools.clone()
        };
        let shape = tools_json(&tools);
        if state.live.is_none() {
            let input = state.initial.take().ok_or_else(|| {
                failure(
                    "MiniCPM live session cannot replay captured media or reconnect automatically.",
                )
            })?;
            let (input, video, known_units) = match input {
                OmniInput::LiveVision(input) => (input, true, None),
                OmniInput::Audio(input) => (input, false, None),
                OmniInput::AudioFile { input, samples } => {
                    (input, false, Some(samples.div_ceil(AUDIO_RATE)))
                }
                OmniInput::Video { input, units } => (input, true, Some(units)),
                OmniInput::InspectFile { .. } => {
                    return Err(failure("Static file belongs to the HTTP inspection route."));
                }
                OmniInput::Text(_) => {
                    return Err(failure(
                        "MiniCPM FC requires audio or synchronized video input.",
                    ));
                }
            };
            // Prior conversation from the ledger is deliberately not inserted
            // in system instructions: the FC protocol does not provide
            // historical user/assistant/tool roles on session.init.
            let native_instructions = format!(
                "{instructions}\n\nUse native function-call events. This live connection has fresh conversation context; listen for the user's present instruction.\n{}",
                spoken_language_instruction(&self.response_language)
            );
            let config = RealtimeConfig {
                endpoint: self.endpoint.clone(),
                model: request.model.clone(),
                api_key: (!self.api_key.is_empty()).then(|| self.api_key.clone()),
                protocol: match self.protocol {
                    OmniProtocol::MiniCpm => RealtimeProtocol::MiniCpm,
                    OmniProtocol::MiniCpmCpp => RealtimeProtocol::MiniCpmCpp,
                    _ => return Err(failure("Not a MiniCPM FC transport.")),
                },
                instructions: native_instructions.clone(),
                tools,
                output_audio: self.output_audio,
                max_output_tokens: request.max_tokens,
                reference_audio_wav: self.reference_audio_wav.clone(),
                video,
            };
            let fixed = native_instructions
                .len()
                .saturating_add(shape.len())
                .div_ceil(2)
                .saturating_add(request.max_tokens as usize);
            // Bound native units before any selected file is sent. Reserve
            // as many of the bounded drain units as fit, for both
            // audio and explicit prerecorded video's held real final frame.
            let unit_tokens = if video { 4_096 } else { 256 };
            // Audio-only FC can need several units to acknowledge tool results
            // and produce a final spoken slot. AV drain holds the explicitly
            // authorized last image, so retain its smaller resource budget.
            let drain_budget = if video { 5 } else { 16 };
            let available_units =
                (self.context_window as usize).saturating_sub(fixed) / unit_tokens;
            let max_live = if let Some(units) = known_units {
                if units == 0 || units > self.capture_seconds as usize || units > available_units {
                    return Err(failure(
                        "The selected media file does not fit this MiniCPM session; no media was sent. Shorten it or increase the configured context.",
                    ));
                }
                units
            } else {
                let reserve = drain_budget.min(available_units.saturating_sub(1));
                let context_units = available_units.saturating_sub(reserve);
                if self.capture_seconds == 0 {
                    context_units
                } else {
                    (self.capture_seconds as usize).min(context_units)
                }
            };
            if max_live == 0 {
                return Err(failure(
                    "MiniCPM audio/video session has insufficient conservative context budget.",
                ));
            }
            let max_drain_units = drain_budget.min(available_units.saturating_sub(max_live));
            let max_seconds = u32::try_from(max_live)
                .map_err(|_| failure("MiniCPM context unit count exceeds supported range"))?;
            if known_units.is_none() {
                output(&self.output, OmniOutput::CaptureLimit(max_seconds), cancel).await?;
            }
            let live = MiniLiveHandle::start(
                config,
                input,
                self.output.clone(),
                max_seconds,
                max_drain_units,
                cancel.clone(),
            )
            .await
            .map_err(|e| failure(e.to_string()))?;
            state.instructions = instructions;
            state.tool_shape = shape;
            state.live = Some(live);
        } else {
            if state.instructions != instructions || state.tool_shape != shape {
                return Err(failure(
                    "MiniCPM live instructions or tools changed during the connection.",
                ));
            }
            let pending = state
                .pending
                .take()
                .ok_or_else(|| failure("MiniCPM previous model segment was not committed."))?;
            let events = continuation(&request.messages, pending)?;
            if events
                .iter()
                .any(|event| !matches!(event, ClientEvent::ToolResult { .. }))
            {
                return Err(failure(
                    "MiniCPM FC cannot inject a typed continuation into live audio. Continue in a new turn.",
                ));
            }
            let live = state
                .live
                .as_ref()
                .ok_or_else(|| failure("MiniCPM live session ended; start another turn."))?;
            for event in events {
                if let ClientEvent::ToolResult { call_id, output } = event {
                    live.tool_result(call_id, output)
                        .await
                        .map_err(|e| failure(e.to_string()))?;
                }
            }
        }

        let mut calls = Vec::new();
        let mut got_content = false;
        let mut text_bytes = 0usize;
        let actor = state
            .live
            .as_mut()
            .ok_or_else(|| failure("MiniCPM live session ended; start another turn."))?;
        loop {
            let event = tokio::select! {
                _ = cancel.cancelled() => return Err(cancelled()),
                r = actor.recv() => r.map_err(|e| failure(e.to_string()))?,
            };
            match event {
                ServerEvent::TextDelta(text) => {
                    bound_text(&mut text_bytes, &text)?;
                    got_content |= !text.is_empty();
                    emit(tx, StreamEvent::Delta(text))?;
                }
                ServerEvent::ReasoningDelta(text) => {
                    bound_text(&mut text_bytes, &text)?;
                    emit(tx, StreamEvent::ReasoningDelta(text))?;
                }
                ServerEvent::InputTranscript(text) => {
                    bound_transcript(&mut state.transcripts, &mut state.transcript_bytes, &text)?;
                }
                ServerEvent::Usage(usage) => emit(tx, StreamEvent::Usage(usage))?,
                ServerEvent::ToolCall(call) => {
                    if calls.iter().any(|prev: &ToolCall| prev.id == call.id)
                        || call.id.is_empty()
                        || !call.arguments.is_object()
                        || request.tool_choice.as_deref() == Some("none")
                    {
                        return Err(failure(
                            "MiniCPM returned an invalid, disabled or duplicate tool call.",
                        ));
                    }
                    calls.push(call);
                }
                ServerEvent::UnitCommitted if !calls.is_empty() => {
                    // FC tool calls leave the transport only after the actual
                    // input unit committed. The actor itself stays alive.
                    for (index, call) in calls.iter().enumerate() {
                        emit(
                            tx,
                            StreamEvent::ToolCallDelta {
                                index,
                                id: Some(call.id.clone()),
                                name: Some(call.name.clone()),
                                arguments: Some(call.arguments.to_string()),
                            },
                        )?;
                    }
                    emit(tx, StreamEvent::Finish("tool_calls".into()))?;
                    state.pending = Some(PendingReply {
                        calls,
                        assistant: None,
                    });
                    return Ok(());
                }
                ServerEvent::Closed => {
                    if !calls.is_empty() {
                        return Err(failure(
                            "MiniCPM live session ended before its tool-call unit committed.",
                        ));
                    }
                    // Explicitly ended capture and actor drained actual
                    // committed units/results; never claim a spoken unit is
                    // a final response. A listening-only conversation gets
                    // an honest ledger marker, not a generated transcript.
                    if !got_content {
                        emit(
                            tx,
                            StreamEvent::Delta(
                                "[Live conversation ended; no final text supplied]".into(),
                            ),
                        )?;
                    }
                    emit(tx, StreamEvent::Finish("stop".into()))?;
                    state.pending = Some(PendingReply {
                        calls,
                        assistant: None,
                    });
                    return Ok(());
                }
                ServerEvent::Error(message) => return Err(failure(message)),
                ServerEvent::ResponseDone { .. } => {
                    return Err(failure("Unexpected turn-based completion on FC transport."));
                }
                ServerEvent::AudioDelta { .. }
                | ServerEvent::Ready
                | ServerEvent::UnitCommitted
                | ServerEvent::SpeechEnded
                | ServerEvent::AudioUnitDrained
                | ServerEvent::ToolResultConsumed { .. }
                | ServerEvent::Listening => {
                    // UI audio and captions are independently routed by the
                    // actor; no duplicate playback here.
                }
            }
        }
    }
}
