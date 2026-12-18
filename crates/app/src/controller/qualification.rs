//! Timed loopback acceptance on the exact packaged binary. Only the CLI can
//! opt in, never a saved session. No file edits, generated input events or
//! control sockets. All commands go through the ordinary controller.
use super::{AppConfig, ChannelId, ControlCommand, Launch, MediaError};
use skmix_config::InputSourceConfig as Source;

fn local_rtmp(url: &str) -> bool {
    url.strip_prefix("rtmp://")
        .and_then(|v| v.split_once('/'))
        .is_some_and(|(address, path)| {
            !path.is_empty()
                && address
                    .parse::<std::net::SocketAddr>()
                    .is_ok_and(|a| a.ip().is_loopback() && a.port() != 0)
        })
}

pub(super) fn validate(cfg: &AppConfig, options: &Launch) -> Result<(), MediaError> {
    let o = &cfg.outputs;
    if options.session.is_some()
        || cfg.inputs.iter().any(|input| {
            !matches!(
                input.source,
                Source::Disabled
                    | Source::TestPattern { .. }
                    | Source::Png { .. }
                    | Source::Mp4Loop { .. }
            )
        })
        || options.metrics.is_none()
        || options.seconds.unwrap_or_default() < 100
        || o.sdi.enabled
        || o.hdmi.enabled
        || !o.recording.enabled
        || !o
            .rtmp
            .iter()
            .all(|target| target.enabled && local_rtmp(&target.url))
        || (o.srt.enabled && o.srt.address != "127.0.0.1")
        || cfg.encode.stream.bitrate_kbps != 8000
    {
        return Err(MediaError::InvalidConfig(
            "Local qualification needs two loopback RTMP targets, recording, 8000 kbps, metrics and at least 100 seconds".into(),
        ));
    }
    Ok(())
}

pub(super) struct Plan {
    step: u64,
    cut: u64,
    end: u64,
    channel: usize,
    rates: std::iter::Peekable<std::vec::IntoIter<(u64, u32)>>,
}

impl Plan {
    pub fn new(fps: u64, duration: u64) -> Self {
        let end = duration.saturating_mul(fps);
        // Keep the 30-minute qualification unchanged. Offset long-run rate
        // requests from cuts and ten-minute samples for event attribution.
        let soak = duration == 28_800;
        let step = if soak { 150 } else { 15 } * fps;
        let rates = if soak {
            (1..16)
                .map(|i| {
                    (
                        (1800 * i + 45) * fps,
                        [8000, 6000, 7000][usize::try_from(i % 3).unwrap_or_default()],
                    )
                })
                .collect()
        } else {
            vec![(end / 4, 6000), (end / 2, 4000), (end / 4 * 3, 7000)]
        };
        Self {
            step,
            cut: step,
            end,
            channel: 0,
            rates: rates.into_iter().peekable(),
        }
    }

    pub fn next(&mut self, ticks: u64) -> Option<ControlCommand> {
        if ticks >= self.end {
            return None;
        }
        if let Some((_, rate)) = self.rates.next_if(|(at, _)| ticks >= *at) {
            return Some(ControlCommand::SetStreamBitrateKbps(rate));
        }
        if ticks < self.cut {
            return None;
        }
        self.cut = self.cut.saturating_add(self.step);
        self.channel = (self.channel + 1) % ChannelId::ALL.len();
        Some(ControlCommand::Cut(ChannelId::ALL[self.channel]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restrict_targets_to_literal_loopback_sockets() {
        assert!(local_rtmp("rtmp://127.0.0.1:1985/live"));
        for url in [
            "rtmp://127.0.0.1.example:1935/live",
            "rtmp://127.0.0.1:80@other/live",
            "rtmp://192.0.2.1:1935/live",
        ] {
            assert!(!local_rtmp(url));
        }
    }
    #[test]
    fn soak_separates_rate_changes_from_cuts() {
        let mut plan = Plan::new(60, 28_800);
        let mut counts = [0, 0];
        for s in 0..=28_800 {
            match plan.next(s * 60) {
                Some(ControlCommand::Cut(_)) => {
                    assert_eq!(s % 150, 0);
                    counts[0] += 1;
                }
                Some(ControlCommand::SetStreamBitrateKbps(rate)) => {
                    assert_eq!(s % 1800, 45);
                    assert!((6000..=8000).contains(&rate));
                    counts[1] += 1;
                }
                _ => {}
            }
        }
        assert_eq!(counts, [191, 15]);
    }
    #[test]
    fn cut_and_rate_coincidence_preserves_both_commands() {
        for fps in [50, 60] {
            let mut plan = Plan::new(fps, 1800);
            let mut cuts = 0;
            let mut rates = Vec::new();
            for tick in 0..=1800 * fps {
                match plan.next(tick) {
                    Some(ControlCommand::SetStreamBitrateKbps(rate)) => {
                        rates.push((tick / fps, rate));
                    }
                    Some(ControlCommand::Cut(_)) => cuts += 1,
                    _ => {}
                }
            }
            assert_eq!(rates, [(450, 6000), (900, 4000), (1350, 7000)]);
            assert_eq!(cuts, 119);
        }
    }
}
