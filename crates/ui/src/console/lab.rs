//! Optional local operator rehearsal. Pointer and keyboard events stay inside
//! this egui context, even when the OS focus belongs to a different project.
#[cfg(feature = "lab")]
use egui::{Context, Event, Key, Modifiers, PointerButton, Pos2, RawInput};

pub(super) fn mark(response: &egui::Response, name: &'static str) {
    #[cfg(feature = "lab")]
    response
        .ctx
        .data_mut(|d| d.insert_temp(egui::Id::new(("lab", name)), response.rect.center()));
    #[cfg(not(feature = "lab"))]
    let _ = (response, name);
}

#[cfg(feature = "lab")]
#[derive(Default)]
pub(crate) struct Rehearsal {
    step: usize,
    settle: usize,
}

#[cfg(feature = "lab")]
enum Operation {
    Click(&'static str),
    Type(&'static str),
    Enter,
}

#[cfg(feature = "lab")]
impl Rehearsal {
    pub(super) fn requested() -> Option<Self> {
        (std::env::var_os("SKMIX_LAB_BITRATE").as_deref() == Some(std::ffi::OsStr::new("1")))
            .then(Self::default)
    }

    pub(crate) fn events(&mut self, ctx: &Context, frame: &crate::Frame, raw: &mut RawInput) {
        use Operation::{Click, Enter, Type};
        const STEPS: &[(u64, Operation)] = &[
            (20, Click("panel-rate")),
            (20, Type("6000")),
            (20, Click("panel-apply")),
            (40, Click("settings")),
            (40, Click("quality")),
            (40, Click("quality-rate")),
            (40, Type("4000")),
            (40, Enter),
            (40, Click("quality-apply")),
            (60, Click("panel-rate")),
            (60, Type("7000")),
            (60, Click("panel-apply")),
        ];
        let Some((at, action)) = STEPS.get(self.step) else {
            return;
        };
        let clock = &frame.snapshot.clock;
        if clock.ticks < at * u64::from(clock.fps.fps_num()) {
            return;
        }
        if self.settle > 0 {
            self.settle -= 1;
            return;
        }
        let push_key = |raw: &mut RawInput, key, modifiers| {
            raw.events.extend([true, false].map(|pressed| Event::Key {
                key,
                physical_key: Some(key),
                pressed,
                repeat: false,
                modifiers,
            }));
        };
        match action {
            Click(id) => {
                let key = egui::Id::new(("lab", id));
                let Some(pos) = ctx.data_mut(|d| d.get_temp::<Pos2>(key)) else {
                    return;
                };
                raw.events.push(Event::PointerMoved(pos));
                raw.events
                    .extend([true, false].map(|pressed| Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::NONE,
                    }));
            }
            Type(text) => {
                push_key(raw, Key::A, Modifiers::CTRL | Modifiers::COMMAND);
                raw.events.push(Event::Text((*text).to_owned()));
            }
            Enter => push_key(raw, Key::Enter, Modifiers::NONE),
        }
        self.step += 1;
        self.settle = 3;
    }
}

#[cfg(all(test, feature = "lab"))]
mod tests {
    use super::*;
    use crate::{console::Console, Action, Frame};
    use skmix_config::{AppConfig, RecordingMode};
    use skmix_core::{ControlCommand, OutputStatus};

    #[test]
    fn operator_uses_live_panel_and_quality_modal_without_touching_outputs() {
        let ctx = Context::default();
        Console::style(&ctx);
        let mut cfg = AppConfig::default();
        cfg.encode.recording_mode = RecordingMode::SameAsStream;
        cfg.encode.stream.set_bitrate_kbps(8000).unwrap();
        cfg.outputs.recording.enabled = true;
        let mut frame = Frame::new(&cfg);
        frame.snapshot.outputs[2].0 = OutputStatus::Running;
        frame.snapshot.target_stream_bitrate_kbps = 8000;
        let mut console = Console::new(cfg);
        let mut lab = Rehearsal::default();
        let mut log = vec![];
        for i in 0..110 {
            let time = f64::from(i) * 0.02;
            let seconds = if i < 4 {
                0
            } else if i < 28 {
                20
            } else if i < 77 {
                40
            } else {
                60
            };
            frame.snapshot.clock.ticks = seconds * u64::from(frame.snapshot.clock.fps.fps_num());
            let mut raw = RawInput {
                time: Some(time),
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2(1700., 925.),
                )),
                ..RawInput::default()
            };
            lab.events(&ctx, &frame, &mut raw);
            let _ = ctx.run(raw, |ctx| console.draw(ctx, &frame));
            for action in console.actions.drain(..) {
                match action {
                    Action::Control(ControlCommand::SetStreamBitrateKbps(rate)) => {
                        log.push(("panel", rate));
                        frame.snapshot.target_stream_bitrate_kbps = rate;
                        console.config.encode.stream.set_bitrate_kbps(rate).unwrap();
                    }
                    Action::Apply(next) => {
                        assert!(next.outputs.recording.enabled);
                        let p = &next.encode.stream;
                        assert_eq!(p.max_bitrate_kbps, Some(p.bitrate_kbps));
                        assert_eq!(p.vbv_buffer_kbps, Some(p.bitrate_kbps));
                        log.push(("settings", p.bitrate_kbps));
                        frame.snapshot.target_stream_bitrate_kbps = p.bitrate_kbps;
                    }
                    Action::Refresh => {}
                    _ => panic!("unexpected operator action"),
                }
            }
        }
        assert_eq!(
            log,
            [("panel", 6000), ("settings", 4000), ("panel", 7000)],
            "step {}",
            lab.step
        );
    }
}
