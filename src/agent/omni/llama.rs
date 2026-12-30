//! Turn-based llama.cpp native realtime bridge.

use super::*;

impl OmniTurnProvider {
    pub(super) async fn chat_llama(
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
                failure("Realtime turn is closed; start another turn.")
            });
        }
        if request.response_schema.is_some() || !request.stop.is_empty() {
            return Err(failure(
                "Realtime cannot enforce the configured response schema or stop sequences.",
            ));
        }
        if request
            .tool_choice
            .as_deref()
            .is_some_and(|choice| !matches!(choice, "auto" | "none" | "required"))
        {
            return Err(failure(
                "Realtime cannot enforce the configured tool_choice.",
            ));
        }
        // This endpoint's realtime protocol accepts text and audio, not pixel
        // messages. Do not silently substitute a guessed image description.
        if request.messages.iter().any(
            |message| matches!(message, ChatMessage::User { images, .. } if !images.is_empty()),
        ) {
            return Err(failure(
                "This realtime transport does not accept image content; use the normal chat's native image input.",
            ));
        }
        let system = leading_system(&request.messages)?;
        let shape = tools_json(&request.tools);
        if state.session.is_none() {
            let input = state.initial.take().ok_or_else(|| {
                failure(
                    "Realtime microphone/history cannot be replayed after a dropped connection.",
                )
            })?;
            let payload = opening_payload(&request.messages)?;
            let language_instruction = spoken_language_instruction(&self.response_language);
            let estimated = system
                .len()
                .saturating_add(language_instruction.len())
                .saturating_add(payload.len())
                .saturating_add(shape.len())
                .div_ceil(2);
            if estimated.saturating_add(request.max_tokens as usize) > self.context_window as usize
            {
                return Err(failure(
                    "Serialized realtime history exceeds the conservative context limit; compact in chat mode.",
                ));
            }
            let known_samples = match &input {
                OmniInput::AudioFile { samples, .. } => Some(*samples),
                _ => None,
            };
            if let Some(samples) = known_samples {
                let audio_tokens = samples.div_ceil(AUDIO_RATE).saturating_mul(128);
                if samples == 0
                    || samples > self.capture_seconds as usize * AUDIO_RATE
                    || estimated
                        .saturating_add(audio_tokens)
                        .saturating_add(request.max_tokens as usize)
                        > self.context_window as usize
                {
                    return Err(failure(
                        "The selected audio file does not fit this realtime turn; no audio was sent. Shorten it or compact the conversation.",
                    ));
                }
            }
            let config = RealtimeConfig {
                endpoint: self.endpoint.clone(),
                model: request.model.clone(),
                api_key: (!self.api_key.is_empty()).then(|| self.api_key.clone()),
                protocol: RealtimeProtocol::LlamaCpp,
                instructions: format!(
                    "{system}\n\nUse the native realtime function-call events, not textual tool calls.\n{language_instruction}"
                ),
                tools: request.tools.clone(),
                output_audio: self.output_audio,
                max_output_tokens: request.max_tokens,
                reference_audio_wav: None,
                video: false,
            };
            let mut session = tokio::select! {
                _ = cancel.cancelled() => return Err(cancelled()),
                r = tokio::time::timeout(self.idle_timeout, RealtimeSession::connect(config, cancel)) => {
                    r.map_err(|_| failure("Realtime connection timed out."))?.map_err(|e| failure(e.to_string()))?
                }
            };
            if session.capabilities().full_duplex
                || session.capabilities().input_sample_rate != AUDIO_RATE as u32
            {
                return Err(failure(
                    "Expected turn-based 16 kHz realtime; incompatible backend capabilities.",
                ));
            }
            // A fresh server accepts user-role messages only. Previous
            // records are role-labeled data, not elevated system instructions.
            send(
                &mut session,
                ClientEvent::Text(payload),
                cancel,
                self.idle_timeout,
            )
            .await?;
            let input = match input {
                OmniInput::Audio(input) | OmniInput::AudioFile { input, .. } => Some(input),
                OmniInput::Text(_) => None,
                OmniInput::InspectFile { .. } => {
                    return Err(failure("Static files require the HTTP inspection route."));
                }
                OmniInput::Video { .. } | OmniInput::LiveVision(_) => {
                    return Err(failure("Video requires the MiniCPM transport."));
                }
            };
            if let Some(mut input) = input {
                output(&self.output, OmniOutput::ReadyForAudio, cancel).await?;
                let max_samples = (self.capture_seconds as usize).saturating_mul(AUDIO_RATE);
                let deadline =
                    tokio::time::sleep(Duration::from_secs(u64::from(self.capture_seconds) + 10));
                tokio::pin!(deadline);
                let mut samples = 0usize;
                loop {
                    let next = tokio::select! {
                        _ = cancel.cancelled() => return Err(cancelled()),
                        _ = &mut deadline => return Err(failure("Microphone turn timed out without commit; audio discarded by closing the session.")),
                        next = input.recv() => next,
                    };
                    match next {
                        Some(OmniAudioInput::Frame(pcm)) => {
                            if pcm.is_empty() || pcm.len() > MAX_FRAME_SAMPLES {
                                return Err(failure("Invalid microphone audio frame."));
                            }
                            samples = samples.saturating_add(pcm.len());
                            if samples > max_samples {
                                return Err(failure(
                                    "Microphone turn exceeded its configured audio limit.",
                                ));
                            }
                            // The model consumes native PCM bytes, not ASR text.
                            // Budget conservatively for unmeasured audio tokens;
                            // exact realtime context accounting remains backend-
                            // dependent, so reserve 128 tokens/second.
                            let estimated_audio = samples.div_ceil(AUDIO_RATE).saturating_mul(128);
                            if estimated
                                .saturating_add(estimated_audio)
                                .saturating_add(request.max_tokens as usize)
                                > self.context_window as usize
                            {
                                return Err(failure(
                                    "Not enough estimated realtime context for this audio; compact or shorten the spoken turn.",
                                ));
                            }
                            send(
                                &mut session,
                                ClientEvent::Audio { pcm },
                                cancel,
                                self.idle_timeout,
                            )
                            .await?;
                        }
                        Some(OmniAudioInput::Commit) if samples > 0 => {
                            if known_samples.is_some_and(|known| known != samples) {
                                return Err(failure(
                                    "Audio file input ended with a different sample count; no reply requested.",
                                ));
                            }
                            send(&mut session, ClientEvent::Commit, cancel, self.idle_timeout)
                                .await?;
                            break;
                        }
                        Some(OmniAudioInput::Commit) => {
                            return Err(failure("No microphone audio was captured."));
                        }
                        Some(
                            OmniAudioInput::Unit { .. }
                            | OmniAudioInput::CommitFile
                            | OmniAudioInput::CommitFrozen,
                        ) => {
                            return Err(failure(
                                "Video units require the MiniCPM full-duplex transport.",
                            ));
                        }
                        None => {
                            return Err(failure(
                                "Microphone input ended without commit; no reply requested.",
                            ));
                        }
                    }
                }
            }
            state.instructions = system;
            state.tool_shape = shape;
            state.initial_cap = request.max_tokens;
            state.session = Some(session);
        } else {
            if state.instructions != system || state.tool_shape != shape {
                return Err(failure(
                    "Realtime instructions or tools changed during the turn; start another turn.",
                ));
            }
            let pending = state
                .pending
                .take()
                .ok_or_else(|| failure("Realtime prior response did not finish."))?;
            let events = continuation(&request.messages, pending)?;
            let session = state
                .session
                .as_mut()
                .ok_or_else(|| failure("Realtime session ended; start another turn."))?;
            for event in events {
                send(session, event, cancel, self.idle_timeout).await?;
            }
        }
        if request.max_tokens > state.initial_cap {
            return Err(failure(
                "Realtime response budget changed; start a new turn to increase its cap.",
            ));
        }
        let session = state
            .session
            .as_mut()
            .ok_or_else(|| failure("Realtime session ended; start another turn."))?;
        send(
            session,
            ClientEvent::RespondWith {
                max_output_tokens: request.max_tokens,
                tool_choice: request.tool_choice.clone(),
            },
            cancel,
            self.idle_timeout,
        )
        .await?;
        let mut calls = Vec::new();
        let mut got_text = false;
        let mut got_audio = false;
        let mut text_bytes = 0usize;
        loop {
            let event = tokio::select! {
                _ = cancel.cancelled() => return Err(cancelled()),
                r = tokio::time::timeout(self.idle_timeout, session.recv()) => {
                    r.map_err(|_| failure("Realtime response stalled."))?.map_err(|e| failure(e.to_string()))?
                },
            };
            match event {
                ServerEvent::TextDelta(text) => {
                    bound_text(&mut text_bytes, &text)?;
                    got_text |= !text.is_empty();
                    emit(tx, StreamEvent::Delta(text))?;
                }
                ServerEvent::ReasoningDelta(text) => {
                    bound_text(&mut text_bytes, &text)?;
                    emit(tx, StreamEvent::ReasoningDelta(text))?;
                }
                ServerEvent::InputTranscript(text) => {
                    bound_transcript(&mut state.transcripts, &mut state.transcript_bytes, &text)?;
                    output(&self.output, OmniOutput::InputTranscript(text), cancel).await?;
                }
                ServerEvent::AudioDelta { pcm, sample_rate } => {
                    if !(8_000..=192_000).contains(&sample_rate) || pcm.is_empty() {
                        return Err(failure("Invalid realtime audio output."));
                    }
                    state.audio_seconds += pcm.len() as f64 / f64::from(sample_rate);
                    if state.audio_seconds > MAX_REPLY_AUDIO_SECONDS as f64 {
                        return Err(failure("Realtime audio output exceeded the turn limit."));
                    }
                    got_audio = true;
                    output(&self.output, OmniOutput::Audio { pcm, sample_rate }, cancel).await?;
                }
                ServerEvent::Usage(usage) => emit(tx, StreamEvent::Usage(usage))?,
                ServerEvent::ToolCall(call) => {
                    // Even a complete JSON call is not dispatchable until the
                    // response completed. No effects from cancelled replies.
                    if calls.iter().any(|prev: &ToolCall| prev.id == call.id)
                        || call.id.is_empty()
                        || !call.arguments.is_object()
                    {
                        return Err(failure("Invalid or duplicate realtime tool call."));
                    }
                    if request.tool_choice.as_deref() == Some("none") {
                        return Err(failure(
                            "Backend returned a tool call when tools were disabled.",
                        ));
                    }
                    calls.push(call);
                }
                ServerEvent::ResponseDone { cancelled: true } => return Err(cancelled()),
                ServerEvent::ResponseDone { cancelled: false } => {
                    if got_audio && !got_text && calls.is_empty() {
                        // Honest ledger placeholder when a backend did not
                        // emit text alongside its spoken output.
                        emit(
                            tx,
                            StreamEvent::Delta("[Spoken reply; backend supplied no text]".into()),
                        )?;
                    }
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
                    let reason = if calls.is_empty() {
                        "stop"
                    } else {
                        "tool_calls"
                    };
                    emit(tx, StreamEvent::Finish(reason.into()))?;
                    state.pending = Some(PendingReply {
                        calls,
                        assistant: None,
                    });
                    return Ok(());
                }
                ServerEvent::Error(message) => return Err(failure(message)),
                ServerEvent::Closed => {
                    return Err(failure(
                        "Realtime connection closed before a completed response.",
                    ));
                }
                ServerEvent::UnitCommitted
                | ServerEvent::Listening
                | ServerEvent::SpeechEnded
                | ServerEvent::AudioUnitDrained
                | ServerEvent::ToolResultConsumed { .. } => {
                    // Never reinterpret asynchronous FC units as a settled
                    // turn-based response.
                    return Err(failure(
                        "Unexpected full-duplex event on turn-based transport.",
                    ));
                }
                ServerEvent::Ready => {}
            }
        }
    }
}
