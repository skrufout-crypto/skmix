//! Optional lab build only. Exercise the live event loop, widgets and
//! controller with deterministic actions at media clock boundaries.
use crate::controller::{Port, Request};
use skmix_config::{AppConfig, InputSourceConfig};
use skmix_core::{AudioBusId, ChannelId, OutputId};
use std::collections::VecDeque;
use ui::{Frame, Script};

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Scenario {
    Gui,
    Hdmi,
    Buses,
    Srt,
    Shutdown,
    Decklink,
    Preview,
}
enum Event {
    Gui(Script),
    Restart,
}
#[derive(Default)]
pub(crate) struct Plan {
    actions: VecDeque<(u64, Event)>,
}
impl Plan {
    pub fn new(scenario: Option<Scenario>, config: &AppConfig) -> Self {
        let mut plan = Self::default();
        match scenario {
            Some(Scenario::Gui) => plan.operator(config),
            Some(Scenario::Hdmi) => {
                for (second, on) in [(5, true), (307, false), (311, true), (318, false)] {
                    plan.push(second, Script::Hdmi(on));
                }
            }
            Some(Scenario::Buses) => {
                plan.push(20, Script::Matrix(3));
                plan.push(37, Script::Matrix(5));
                plan.push(38, Script::Shortcuts(1));
                for (second, output, bus) in [
                    (120, OutputId::Ndi, AudioBusId::Master),
                    (133, OutputId::Ndi, AudioBusId::BusA),
                    (270, OutputId::Rtmp2, AudioBusId::BusB),
                    (274, OutputId::Rtmp2, AudioBusId::BusA),
                ] {
                    plan.push(second, Script::Route(output, bus));
                }
            }
            Some(Scenario::Srt) => {
                for second in [8, 14, 20] {
                    plan.actions.push_back((second * 1000, Event::Restart));
                }
            }
            Some(Scenario::Shutdown) => plan.push(14, Script::Close),
            Some(Scenario::Preview) => {
                plan.push(6, Script::Settings(true));
                plan.push(12, Script::Settings(false));
                plan.push(14, Script::Matrix(3));
                plan.push(19, Script::Close);
            }
            Some(Scenario::Decklink) => {
                let id = ChannelId::ALL[3];
                plan.push(3, Script::Settings(true));
                plan.push(6, Script::DeckLink(id, 3));
                plan.push(8, Script::Settings(false));
                plan.push(12, Script::Shortcuts(4));
                for (second, on) in [(16, true), (318, false), (321, true), (328, false)] {
                    plan.push(second, Script::Hdmi(on));
                }
            }
            None => {}
        }
        plan
    }
    fn push(&mut self, second: u64, s: Script) {
        self.actions.push_back((second * 1000, Event::Gui(s)));
    }
    fn operator(&mut self, cfg: &AppConfig) {
        self.push(4, Script::Shortcuts(1));
        self.push(17, Script::Settings(true));
        self.push(28, Script::Settings(false));
        self.push(32, Script::Settings(true));
        let id = ChannelId::ALL[1];
        let png = &cfg.inputs[1];
        let test = InputSourceConfig::TestPattern {
            width: 1280,
            height: 720,
            fps: 30,
            tone_hz: 660,
        };
        for (t, source) in [
            (35, test.clone()),
            (45, png.source.clone()),
            (55, test),
            (65, cfg.inputs[2].source.clone()),
            (82, png.source.clone()),
        ] {
            let mut input = png.clone();
            input.source = source;
            self.push(t, Script::ApplyInput(id, input));
        }
        self.push(90, Script::Settings(false));
        for (t, i) in [(96, 2), (100, 3), (105, 4), (113, 1)] {
            self.push(t, Script::Shortcuts(i));
        }
        self.push(120, Script::Gain(-6.));
        self.push(123, Script::Mute(true));
        self.push(126, Script::Mute(false));
        self.push(129, Script::Gain(0.));
        for step in (0..20u32).chain((0..20u32).rev()).enumerate() {
            let (i, k) = step;
            self.actions.push_back((
                150_000 + i as u64 * 100,
                Event::Gui(Script::Resize(1344 + k * 16, 756 + k * 9)),
            ));
        }
        self.push(155, Script::Resize(1740, 970));
        self.push(180, Script::Minimized(true));
        self.push(190, Script::Minimized(false));
        for i in 0..20u8 {
            self.push(225 + u64::from(i) * 30, Script::Shortcuts(i % 4 + 1));
        }
        self.push(895, Script::Shortcuts(1));
    }
    pub fn poll(&mut self, port: &Port, frame: &mut Frame) {
        let now = frame.snapshot.clock.ticks * 1000 / u64::from(frame.snapshot.clock.fps.fps_num());
        if self.actions.front().is_some_and(|(at, _)| *at <= now) && frame.script.is_none() {
            if let Some((at, event)) = self.actions.pop_front() {
                tracing::info!(at, now, "Operator rehearsal action");
                match event {
                    Event::Gui(script) => frame.script = Some(script),
                    Event::Restart => {
                        let _ = port.send(Request::RestartSrt);
                    }
                }
            }
        }
    }
}
