//! A rate request goes to the codec owner. Only a confirmed value reaches the
//! session file. The existing background controller serializes atomic saves.
use super::{AppConfig, ControlCommand, Duration, Instant, MediaError, Session, TelemetrySnapshot};
use encode::{BitrateRequest, BufferRequest};
use skmix_config::{RateControl, RecordingMode, VideoEncodeProfile};

#[derive(Clone, Copy)]
pub(super) struct Pending {
    edit: BitrateRequest,
    failures: u64,
    deadline: Instant,
}

fn profile(cfg: &mut AppConfig, lane: usize) -> Option<&mut VideoEncodeProfile> {
    if lane == 0 {
        return Some(&mut cfg.encode.stream);
    }
    match &mut cfg.encode.recording_mode {
        RecordingMode::Independent(record) => Some(record),
        RecordingMode::SameAsStream => None,
    }
}

impl Session {
    pub(super) fn change_bitrate(&mut self, lane: usize, rate: u32) -> Result<bool, MediaError> {
        let mut next = self.cfg.clone();
        let p = profile(&mut next, lane).ok_or(MediaError::UnsupportedFormat)?;
        if !matches!(p.rate_control, RateControl::Cbr | RateControl::Vbr) {
            return Err(MediaError::UnsupportedFormat);
        }
        p.set_bitrate_kbps(rate)?;
        if self.queue_rate(lane, rate)? {
            return Ok(false);
        }
        self.configure_live(&next)?;
        self.cfg = next;
        self.state.lock().restored = Some(Box::new(self.cfg.clone()));
        Ok(true)
    }

    fn queue_rate(&mut self, lane: usize, rate: u32) -> Result<bool, MediaError> {
        let stats = self.broadcast.encoders();
        let (current, command) = if lane == 0 {
            (stats.stream, ControlCommand::SetStreamBitrateKbps(rate))
        } else {
            (stats.record, ControlCommand::SetRecordBitrateKbps(rate))
        };
        if !current.active {
            return Ok(false);
        }
        self.broadcast.command(&command)?;
        self.rates[lane] = Some(Pending {
            edit: BitrateRequest {
                kbps: rate,
                buffer: BufferRequest::Keep,
            },
            failures: current.reconfig_failures,
            deadline: Instant::now() + Duration::from_secs(12),
        });
        Ok(true)
    }

    /// Keep a form's other edits while awaiting acceptance of its bitrate.
    /// A profile switch alone is staged until the next start, as before.
    pub(super) fn rates_from_form(&mut self, draft: &mut AppConfig) -> [Option<Pending>; 2] {
        let stats = self.broadcast.encoders();
        let owners = [stats.stream, stats.record];
        std::array::from_fn(|lane| {
            let owner = &owners[lane];
            let p = profile(draft, lane)?;
            let old = profile(&mut self.cfg, lane)?;
            if !owner.active
                || p.bitrate_kbps == old.bitrate_kbps
                || !matches!(old.rate_control, RateControl::Cbr | RateControl::Vbr)
                || !matches!(p.rate_control, RateControl::Cbr | RateControl::Vbr)
            {
                return None;
            }
            let edit = BitrateRequest {
                kbps: p.bitrate_kbps,
                buffer: if p.rate_control != RateControl::Cbr {
                    BufferRequest::Keep
                } else if p.manual_vbv {
                    BufferRequest::Manual(p.vbv_buffer_kbps.unwrap_or(p.bitrate_kbps))
                } else {
                    BufferRequest::Auto
                },
            };
            p.bitrate_kbps = old.bitrate_kbps;
            p.max_bitrate_kbps = old.max_bitrate_kbps;
            p.vbv_buffer_kbps = old.vbv_buffer_kbps;
            p.manual_vbv = old.manual_vbv;
            Some(Pending {
                edit,
                failures: owner.reconfig_failures,
                deadline: Instant::now() + Duration::from_secs(12),
            })
        })
    }

    pub(super) fn queue_form_rates(
        &mut self,
        changes: [Option<Pending>; 2],
    ) -> Result<(), MediaError> {
        if changes.iter().any(Option::is_some) {
            self.broadcast
                .request_rates(changes.map(|item| item.map(|r| r.edit)))?;
            for (slot, change) in self.rates.iter_mut().zip(changes) {
                if change.is_some() {
                    *slot = change;
                }
            }
        }
        Ok(())
    }

    pub(super) fn settle_rates(&mut self, s: &TelemetrySnapshot) {
        if self.rates.iter().all(Option::is_none) {
            return;
        }
        let mut accepted = false;
        let mut failed = false;
        let states = [
            (
                s.target_stream_bitrate_kbps,
                s.bitrate_reconfig_pending,
                s.bitrate_reconfig_failures,
            ),
            (
                s.target_record_bitrate_kbps,
                s.record_bitrate_reconfig_pending,
                s.record_bitrate_reconfig_failures,
            ),
        ];
        for (lane, (rate, busy, failures)) in states.into_iter().enumerate() {
            let Some(request) = self.rates[lane] else {
                continue;
            };
            if !busy && rate == request.edit.kbps {
                if let Some(p) = profile(&mut self.cfg, lane) {
                    match request.edit.buffer {
                        BufferRequest::Keep => {}
                        BufferRequest::Auto => p.manual_vbv = false,
                        BufferRequest::Manual(buffer) => {
                            p.manual_vbv = true;
                            p.vbv_buffer_kbps = Some(buffer);
                        }
                    }
                    accepted |= p.set_bitrate_kbps(rate).is_ok();
                }
            } else if (!busy && failures > request.failures) || Instant::now() >= request.deadline {
                failed = true;
            } else {
                continue;
            }
            self.rates[lane] = None;
        }
        if (accepted || failed) && self.configure_live(&self.cfg.clone()).is_err() {
            tracing::warn!("Failed to stage confirmed bitrate for the next session");
        }
        if accepted {
            self.save_at = Some(Instant::now() + Duration::from_millis(220));
        }
        if failed {
            self.restore_ui("Кодировщик отклонил изменение битрейта. Проверьте текущую скорость.");
        } else if accepted {
            let mut view = self.state.lock();
            view.restored = Some(Box::new(self.cfg.clone()));
            view.notice = Some("Битрейт изменён");
        }
    }
}
