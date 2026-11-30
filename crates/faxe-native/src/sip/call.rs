//! Drives one answered call: media negotiation (G.711, T.38 and the moves
//! between them), then the fax itself in 20 ms steps.
use super::*;

/// RFC 3261 section 14.1 back-off after a re-INVITE collision.
fn t38_glare_delay(receiving: bool, random: u128) -> Duration {
    // We own the Call-ID on outgoing calls. RFC 3261 gives that side
    // 2.1–4 seconds and the answering side 0–2 seconds, in 10 ms units.
    let ticks = if receiving {
        random % 201
    } else {
        210 + random % 191
    };
    Duration::from_millis(ticks as u64 * 10)
}

/// Our own attempt to move the call to another media kind by re-INVITE.
enum Attempt {
    NotStarted,
    Backoff {
        retry_at: Instant,
    },
    Waiting {
        kind: Kind,
        cseq: i32,
        since: Instant,
        cancelling: bool,
        media_ready: bool,
    },
    Accepted,
    Rejected,
}
impl Attempt {
    fn waiting(kind: Kind, cseq: i32) -> Self {
        Self::Waiting {
            kind,
            cseq,
            since: Instant::now(),
            cancelling: false,
            media_ready: false,
        }
    }
}

pub(super) enum FaxMedia {
    Audio(AudioFax),
    Packets(PacketFax),
}

pub(super) struct CallPump {
    started: Instant,
    connected: Option<Instant>,
    pub(super) remote: Option<RemoteMedia>,
    audio: Option<AudioNetwork>,
    packets: Option<PacketNetwork>,
    pub(super) fax: Option<FaxMedia>,
    attempt: Attempt,
    t38_glare_retries: u8,
    direct_retry: bool,
    pub(super) next_frame: Instant,
    cng_samples: usize,
    last_activity_report: Instant,
    reported_bytes: u64,
    receiving: bool,
    ecm: bool,
}

type Progress<'a> = &'a mut dyn FnMut(FaxEvent);
/// `Some` ends the call successfully; errors end it unsuccessfully.
type Step = Result<Option<TransferStats>>;

impl CallPump {
    pub(super) fn new(receiving: bool, ecm: bool) -> Self {
        Self {
            started: Instant::now(),
            connected: None,
            remote: None,
            audio: None,
            packets: None,
            fax: None,
            attempt: Attempt::NotStarted,
            t38_glare_retries: 0,
            direct_retry: false,
            next_frame: Instant::now(),
            cng_samples: 0,
            last_activity_report: Instant::now(),
            reported_bytes: 0,
            receiving,
            ecm,
        }
    }

    /// One non-blocking pass: signaling events, negotiation timers, then at
    /// most one 20 ms media frame.
    pub(super) fn step(
        &mut self,
        sip: &mut Sip,
        sockets: &Sockets,
        request: &SendRequest<'_>,
        cancelled: &impl Fn() -> bool,
        progress: &mut impl FnMut(FaxEvent),
    ) -> Step {
        if cancelled() {
            return Err(Error::Cancelled);
        }
        self.check_call_limits()?;
        sockets.poll_mappings();
        for event in sip.take_events() {
            if let Some(stats) = self.handle_event(event, sip, sockets, request, progress)? {
                return Ok(Some(stats));
            }
        }
        let Some(answered) = self.connected else {
            return Ok(None);
        };
        self.supervise_offer(sip)?;
        if self.fax.is_none() {
            self.choose_fax_transport(sip, request, answered, progress)?;
        }
        let Some(now) = self.frame_due() else {
            return Ok(None);
        };
        let events = self.pump_media(now, progress)?;
        self.report(events, progress)
    }

    fn check_call_limits(&self) -> Result<()> {
        if self.started.elapsed() > Duration::from_secs(30 * 60) {
            return Err(Error::Timeout(
                "Fax exceeded the 30-minute call limit".into(),
            ));
        }
        if self.connected.is_none() && self.started.elapsed() > Duration::from_secs(60) {
            return Err(Error::Timeout(
                "SIP call was not answered within 60 seconds".into(),
            ));
        }
        Ok(())
    }

    fn handle_event(
        &mut self,
        event: Event,
        sip: &mut Sip,
        sockets: &Sockets,
        request: &SendRequest<'_>,
        progress: Progress<'_>,
    ) -> Step {
        match event {
            Event::Connected => {
                progress(FaxEvent::Stage(FaxStage::Connected));
                tracing::debug!("SIP dialog confirmed");
                if self.connected.is_none() {
                    let now = Instant::now();
                    self.connected = Some(now);
                    // Time spent waiting for an answer is not a media clock stall.
                    self.next_frame = now;
                }
            }
            Event::Disconnected(code, reason) => {
                tracing::debug!(code, %reason, "SIP dialog disconnected");
                if self.retry_as_t38(code, request) {
                    sip.release_invite();
                    sip.invite(request, Kind::T38)?;
                    return Ok(None);
                }
                return self.disconnected(
                    format!("Call ended before T.30 completion: {code} {reason}"),
                    progress,
                );
            }
            Event::PeerHangup(reason) => {
                return self.disconnected(
                    format!("Peer ended call before T.30 completion: {reason}"),
                    progress,
                );
            }
            Event::Media(description) => self.media_negotiated(&description, sockets, request)?,
            Event::InviteStarted(cseq) => {
                if let Attempt::Waiting { cseq: current, .. } = &mut self.attempt {
                    *current = cseq;
                }
            }
            Event::InviteFinal(cseq, code) => self.invite_answered(cseq, code, sip, progress)?,
            Event::MediaError(reason) => {
                tracing::warn!(%reason, "Media negotiation error");
                match &mut self.attempt {
                    Attempt::Waiting { media_ready, .. } => *media_ready = false,
                    _ => return Err(Error::Sip(reason)),
                }
            }
            Event::Registered(..) | Event::Flow(..) => (),
            Event::Ringing => progress(FaxEvent::Stage(FaxStage::Ringing)),
        }
        Ok(None)
    }

    /// A peer that rejects the initial audio offer with 488 may still take a
    /// direct T.38 call. Tried once, and only before the call was answered.
    fn retry_as_t38(&mut self, code: i32, request: &SendRequest<'_>) -> bool {
        let retry = request.mode == Mode::Auto
            && !self.receiving
            && self.connected.is_none()
            && code == 488
            && !self.direct_retry;
        if retry {
            self.direct_retry = true;
            self.remote = None;
            self.audio = None;
            self.packets = None;
        }
        retry
    }

    /// Applies newly negotiated remote media to the sockets.
    fn media_negotiated(
        &mut self,
        description: &str,
        sockets: &Sockets,
        request: &SendRequest<'_>,
    ) -> Result<()> {
        let negotiated = sdp::remote(description)?;
        tracing::info!(?negotiated, "Negotiated remote media");
        if let Attempt::Waiting {
            kind, media_ready, ..
        } = &mut self.attempt
        {
            *media_ready = negotiated.kind() == *kind;
        }
        if self.remote.as_ref() == Some(&negotiated) {
            return Ok(());
        }
        if let (Some(network), RemoteMedia::Audio { address, codec }) =
            (&mut self.audio, &negotiated)
            && !matches!(self.fax, Some(FaxMedia::Packets(_)))
        {
            network.update_remote(*address, *codec);
            self.remote = Some(negotiated);
            return Ok(());
        }
        if self.fax.is_some() {
            return Err(Error::Sip(
                "Peer changed media after fax transmission started".into(),
            ));
        }
        match negotiated {
            RemoteMedia::Audio { address, codec } => {
                self.audio = Some(AudioNetwork::new(
                    &sockets.audio,
                    address,
                    codec,
                    sockets.automatic_nat,
                    sockets.audio_mapping.clone(),
                    request.account.audio_playout_delay_ms,
                )?);
            }
            RemoteMedia::T38 {
                address,
                max_datagram,
                ..
            } => {
                self.packets = Some(PacketNetwork::new(
                    &sockets.fax,
                    address,
                    max_datagram,
                    sockets.automatic_nat,
                    sockets.fax_mapping.clone(),
                )?);
            }
        }
        self.remote = Some(negotiated);
        Ok(())
    }

    /// The final response to our own re-INVITE decides where the call goes
    /// next: T.38, back to G.711, a retry after glare, or failure.
    fn invite_answered(
        &mut self,
        cseq: i32,
        code: i32,
        sip: &mut Sip,
        progress: Progress<'_>,
    ) -> Result<()> {
        tracing::debug!(cseq, code, "INVITE transaction final response");
        let Attempt::Waiting {
            cseq: expected,
            kind,
            media_ready,
            ..
        } = self.attempt
        else {
            return Ok(());
        };
        if expected != cseq || code < 200 || matches!(code, 401 | 407) {
            return Ok(());
        }
        if kind == Kind::T38 && code == 491 && self.t38_glare_retries < 2 {
            // RFC 3261 section 14.1: a pending peer INVITE is a
            // collision, not a refusal of T.38. Keep accepting
            // peer offers while backing off, without starting
            // an audio fax that would lock the transport.
            let delay = t38_glare_delay(self.receiving, uuid::Uuid::new_v4().as_u128());
            self.t38_glare_retries += 1;
            tracing::info!(
                retry = self.t38_glare_retries,
                delay_ms = delay.as_millis(),
                "T.38 offer collided; waiting for peer offer or retry"
            );
            self.attempt = Attempt::Backoff {
                retry_at: Instant::now() + delay,
            };
        } else if kind == Kind::T38
            && code >= 300
            && matches!(self.remote, Some(RemoteMedia::Audio { .. }))
        {
            tracing::info!(code, "T.38 offer rejected; continuing with G.711");
            self.attempt = Attempt::Rejected;
        } else if code < 300 && media_ready {
            self.attempt = if kind == Kind::T38 {
                Attempt::Accepted
            } else {
                tracing::info!("G.711 media restored after T.38 negotiation failed");
                Attempt::Rejected
            };
        } else if kind == Kind::T38 {
            // A 2xx ends the transaction even when its SDP is unusable.
            // Confirm audio with the peer before resuming the fax.
            tracing::warn!(code, "T.38 negotiation failed; renegotiating G.711");
            progress(FaxEvent::Stage(FaxStage::FallingBack));
            self.attempt = Attempt::waiting(Kind::Audio, sip.reinvite(Kind::Audio)?);
        } else {
            return Err(Error::Sip(format!(
                "Could not restore G.711 after T.38 negotiation failed (SIP {code})"
            )));
        }
        Ok(())
    }

    /// Cancels a re-INVITE the peer does not answer, and gives up on one
    /// that will not settle either way.
    fn supervise_offer(&mut self, sip: &mut Sip) -> Result<()> {
        match &mut self.attempt {
            Attempt::Waiting {
                kind,
                cseq,
                since,
                cancelling,
                ..
            } if since.elapsed() >= Duration::from_secs(5) && !*cancelling => {
                tracing::warn!(?kind, "Media offer timed out; cancelling re-INVITE");
                sip.cancel_reinvite(*cseq)?;
                *cancelling = true;
            }
            Attempt::Waiting { since, .. } if since.elapsed() > Duration::from_secs(38) => {
                return Err(Error::Timeout(
                    "Media re-INVITE did not settle; refusing an ambiguous audio fallback".into(),
                ));
            }
            _ => (),
        }
        Ok(())
    }

    /// Starts the fax terminal once the media kind is settled, offering T.38
    /// first in automatic mode.
    fn choose_fax_transport(
        &mut self,
        sip: &mut Sip,
        request: &SendRequest<'_>,
        answered: Instant,
        progress: Progress<'_>,
    ) -> Result<()> {
        match self.remote.as_ref() {
            Some(RemoteMedia::T38 { .. }) if matches!(self.attempt, Attempt::Waiting { .. }) => {}
            Some(RemoteMedia::T38 { bit_rate, .. }) => {
                let mut terminal = match self.receiving {
                    true => {
                        PacketFax::receiver_with_ecm(request.file, request.station_id, self.ecm)?
                    }
                    false => PacketFax::transmitter(request.file, request.station_id)?,
                };
                terminal.limit_bit_rate(*bit_rate)?;
                self.fax = Some(FaxMedia::Packets(terminal));
                progress(FaxEvent::Stage(FaxStage::Negotiating));
                sip.lock_media_kind();
                tracing::info!("Sending fax over T.38");
            }
            Some(RemoteMedia::Audio { .. }) => match request.mode {
                Mode::T38 => return Err(Error::Sip("Peer did not accept T.38".into())),
                Mode::G711 => self.start_audio_fax(sip, request, progress)?,
                Mode::Auto if self.t38_offer_due(answered) => {
                    progress(FaxEvent::Stage(FaxStage::OfferingT38));
                    self.attempt = Attempt::waiting(Kind::T38, sip.reinvite(Kind::T38)?);
                    tracing::info!("Requesting T.38 upgrade");
                }
                Mode::Auto if matches!(self.attempt, Attempt::Rejected) => {
                    progress(FaxEvent::Stage(FaxStage::FallingBack));
                    self.start_audio_fax(sip, request, progress)?;
                }
                Mode::Auto => (),
            },
            None if answered.elapsed() > Duration::from_secs(5) => {
                return Err(Error::Sip("Call connected without usable media".into()));
            }
            None => (),
        }
        Ok(())
    }

    /// A caller waits for the answering side to detect fax tones and offer
    /// T.38 itself; an answering fax machine offers at once.
    fn t38_offer_due(&self, answered: Instant) -> bool {
        match &self.attempt {
            Attempt::NotStarted => {
                self.receiving || answered.elapsed() >= Duration::from_millis(3500)
            }
            Attempt::Backoff { retry_at } => Instant::now() >= *retry_at,
            _ => false,
        }
    }

    fn start_audio_fax(
        &mut self,
        sip: &Sip,
        request: &SendRequest<'_>,
        progress: Progress<'_>,
    ) -> Result<()> {
        self.fax = Some(FaxMedia::Audio(match self.receiving {
            true => AudioFax::receiver_with_ecm(request.file, request.station_id, self.ecm)?,
            false => AudioFax::transmitter(request.file, request.station_id)?,
        }));
        sip.lock_media_kind();
        progress(FaxEvent::Stage(FaxStage::Negotiating));
        Ok(())
    }

    /// Advances the 20 ms media clock; `None` while the next frame is not due.
    fn frame_due(&mut self) -> Option<Instant> {
        let now = Instant::now();
        if now < self.next_frame {
            return None;
        }
        if now.duration_since(self.next_frame) > Duration::from_millis(250) {
            tracing::warn!(
                late_ms = now.duration_since(self.next_frame).as_millis(),
                "Fax media clock fell behind"
            );
            self.next_frame = now;
        }
        self.next_frame += Duration::from_millis(20);
        Some(now)
    }

    /// Exchanges one frame of media with the peer and returns what the fax
    /// terminal made of it.
    fn pump_media(&mut self, now: Instant, progress: Progress<'_>) -> Result<Vec<FaxEvent>> {
        match (&mut self.fax, &mut self.audio, &mut self.packets) {
            (Some(FaxMedia::Audio(modem)), Some(network), _) => {
                // RX has its own playout clock. After a worker stall, consume
                // due samples in order even if the TX clock was rescheduled.
                // Bound catch-up so signaling and the other call get a turn.
                for _ in 0..64 {
                    let Some(mut frame) = network.receive()? else {
                        break;
                    };
                    modem.receive(&mut frame);
                }
                network.send(modem.transmit())?;
                if network.last_received.elapsed() > Duration::from_secs(30) {
                    return Err(Error::Timeout("No incoming RTP for 30 seconds".into()));
                }
                modem.events()
            }
            (Some(FaxMedia::Packets(terminal)), _, Some(network)) => {
                for packet in network.receive()? {
                    terminal.receive(packet.sequence, &packet.payload)?;
                }
                terminal.tick();
                for packet in terminal.packets() {
                    network.send(packet)?;
                }
                if !self.receiving
                    && network.transmitted_bytes != self.reported_bytes
                    && self.last_activity_report.elapsed() >= Duration::from_millis(250)
                {
                    self.reported_bytes = network.transmitted_bytes;
                    self.last_activity_report = now;
                    progress(FaxEvent::T38Activity {
                        transmitted_bytes: self.reported_bytes,
                    });
                }
                // SpanDSP's T.30 timers enforce protocol response deadlines;
                // this watchdog detects inactivity in both media directions.
                if network.last_activity.elapsed() > Duration::from_secs(30) {
                    return Err(Error::Timeout(
                        "No T.38 media activity for 30 seconds".into(),
                    ));
                }
                terminal.events()
            }
            (None, Some(network), _) => {
                // No fax terminal yet: keep the RTP path open, as a caller
                // with the CNG calling tone a fax gateway listens for.
                for _ in 0..64 {
                    if network.receive()?.is_none() {
                        break;
                    }
                }
                network.send(calling_tone(&mut self.cng_samples, !self.receiving))?;
                Ok(Vec::new())
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Forwards fax protocol events; completion ends the call.
    fn report(&mut self, events: Vec<FaxEvent>, progress: Progress<'_>) -> Step {
        for event in events {
            if matches!(event, FaxEvent::Negotiated) {
                progress(FaxEvent::Stage(match self.fax {
                    Some(FaxMedia::Packets(_)) => FaxStage::SendingT38,
                    _ => FaxStage::SendingG711,
                }));
            }
            tracing::debug!(?event, "Fax protocol event");
            match event {
                FaxEvent::Completed(outcome) => {
                    progress(FaxEvent::Completed(outcome.clone()));
                    let stats = outcome?;
                    return Ok(Some(stats));
                }
                event => progress(event),
            }
        }
        Ok(None)
    }

    pub(super) fn drain_audio(&mut self) -> Result<()> {
        if let (Some(FaxMedia::Audio(modem)), Some(network)) = (&mut self.fax, &mut self.audio) {
            for mut frame in network.drain()? {
                modem.receive(&mut frame);
            }
        }
        Ok(())
    }

    /// The dialog ended. The fax may nevertheless be complete: deliver media
    /// that is already queued before judging the outcome.
    fn disconnected(&mut self, reason: String, progress: Progress<'_>) -> Step {
        self.drain_audio()?;
        let events = match (&mut self.fax, &mut self.audio, &mut self.packets) {
            (Some(FaxMedia::Audio(modem)), Some(_), _) => {
                // Receive finalization remains in ActiveCall, but draining
                // may have delivered the final DCN and completed T.30.
                if self.receiving {
                    modem.events()?
                } else {
                    modem.end_call()?
                }
            }
            (Some(FaxMedia::Packets(terminal)), _, Some(network)) if !self.receiving => {
                // SIP BYE and the final fax response can become readable in
                // the same poll. Deliver queued media before ending T.30.
                for packet in network.receive()? {
                    terminal.receive(packet.sequence, &packet.payload)?;
                }
                terminal.end_call()?
            }
            _ => Vec::new(),
        };
        for event in events {
            tracing::debug!(?event, "Fax protocol event at call disconnect");
            progress(event.clone());
            if let FaxEvent::Completed(outcome) = event {
                return match outcome {
                    Ok(stats) => {
                        tracing::info!(?stats, "Fax confirmed before peer disconnected");
                        Ok(Some(stats))
                    }
                    Err(error) => Err(Error::Sip(format!("{reason}; {error}"))),
                };
            }
        }
        Err(Error::Sip(reason))
    }
}

/// 20 ms of the T.30 calling tone (1100 Hz, 0.5 s on, 3 s off), or silence.
fn calling_tone(position: &mut usize, audible: bool) -> [i16; FRAME_SAMPLES] {
    std::array::from_fn(|_| {
        let index = *position;
        *position += 1;
        match audible && index % 28000 < 4000 {
            true => {
                (7000.0 * (index as f64 * std::f64::consts::TAU * 1100.0 / 8000.0).sin()) as i16
            }
            false => 0,
        }
    })
}

/// Runs an already-placed call to completion on the current thread.
pub(super) fn run_call(
    sip: &mut Sip,
    sockets: &Sockets,
    request: &SendRequest<'_>,
    cancelled: &impl Fn() -> bool,
    progress: &mut impl FnMut(FaxEvent),
) -> Result<TransferStats> {
    let mut call = CallPump::new(false, true);
    loop {
        sip.poll()?;
        if let Some(stats) = call.step(sip, sockets, request, cancelled, progress)? {
            return Ok(stats);
        }
    }
}

#[cfg(test)]
mod glare_tests {
    use super::*;

    #[test]
    fn retry_delay_uses_call_id_ownership_and_ten_millisecond_steps() {
        for random in 0..1000 {
            for (receiving, low, high) in [(true, 0, 2000), (false, 2100, 4000)] {
                let millis = t38_glare_delay(receiving, random).as_millis();
                assert!((low..=high).contains(&millis));
                assert_eq!(millis % 10, 0);
            }
        }
    }
}
