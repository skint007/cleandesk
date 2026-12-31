//! Lies over the picture during a call, also while the bar is hidden: shows that the microphone is on, and has what one
//! can do about it. It can be moved out of the way.

use std::time::{Duration, Instant};

use cleandesk_proto::{CallState, Microphone};
use eframe::egui::{self, Align2, Button, Color32, Label, Rect, RichText, Stroke, Ui, vec2};

use crate::icons;
use crate::theme::medium;
use crate::voice::Call;

/// How long it says why a call is over.
const OVER_TIME: Duration = Duration::from_secs(8);
/// It can appear just when the user clicks there. That must not count as an answer.
const TOO_SOON: Duration = Duration::from_millis(700);
const BACKGROUND: Color32 = Color32::from_rgb(27, 30, 35);
const OUTLINE: Color32 = Color32::from_rgb(58, 63, 72);
const RECORDING: Color32 = Color32::from_rgb(225, 62, 54);
const HANG_UP: Color32 = Color32::from_rgb(168, 50, 45);
const ACCEPT: Color32 = Color32::from_rgb(24, 125, 62);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    Accept,
    /// Decline, cancel or hang up.
    End,
    /// Turn the own microphone off or on.
    Mute(bool),
}

pub(crate) struct CallPanel {
    /// What was shown the last time, and since when.
    shown: (CallState, Instant),
}

impl CallPanel {
    pub fn new() -> Self {
        Self { shown: (CallState::Off, Instant::now()) }
    }

    /// Notes what is going on. Returns whether someone has just started to call.
    pub fn update(&mut self, state: &CallState) -> bool {
        let is_same = std::mem::discriminant(&self.shown.0) == std::mem::discriminant(state);
        let since = if is_same { self.shown.1 } else { Instant::now() };
        self.shown = (state.clone(), since);
        !is_same && *state == CallState::Offered
    }

    /// `name` is that of the other computer, and `call` what goes on if the call is on.
    pub fn show(
        &self,
        ctx: &egui::Context,
        picture: Rect,
        name: &str,
        call: Option<&Call>,
    ) -> Option<Answer> {
        let (state, since) = &self.shown;
        match state {
            CallState::Off => return None,
            CallState::Over(_) => {
                ctx.request_repaint_after(OVER_TIME.checked_sub(since.elapsed())?);
            }
            _ => {}
        }
        let is_on = matches!(state, CallState::On { .. })
            && call.is_some_and(|call| call.microphone() != Microphone::Muted);
        let area = egui::Area::new(egui::Id::unique("call"))
            .order(egui::Order::Foreground)
            .pivot(Align2::CENTER_BOTTOM)
            // Above the other computer's taskbar.
            .default_pos(picture.center_bottom() - vec2(0.0, 70.0))
            .constrain_to(picture.shrink(8.0))
            .movable(true);
        area.show(ctx, |ui| {
            // On top of the other computer's screen it looks the same in light and dark mode.
            *ui.visuals_mut() = egui::Visuals::dark();
            egui::Frame::new()
                .fill(BACKGROUND)
                .stroke(if is_on { Stroke::new(2.0, RECORDING) } else { Stroke::new(1.0, OUTLINE) })
                .corner_radius(10.0)
                .inner_margin(egui::Margin::symmetric(12, 9))
                .shadow(ui.visuals().popup_shadow)
                .show(ui, |ui| {
                    ui.set_max_width((picture.width() - 60.0).clamp(200.0, 460.0));
                    ui.vertical(|ui| contents(ui, state, *since, name, call, is_on)).inner
                })
                .inner
        })
        .inner
    }
}

fn contents(
    ui: &mut Ui,
    state: &CallState,
    since: Instant,
    name: &str,
    call: Option<&Call>,
    is_on: bool,
) -> Option<Answer> {
    let own = call.map(Call::microphone).unwrap_or_default();
    let (title, detail) = match state {
        CallState::Off => return None,
        CallState::Over(reason) => ("The call is over".into(), Some(sentence(reason))),
        CallState::Asking => (
            format!("Someone at {name} is asked about a call"),
            Some("Until they answer, your mouse and keyboard do nothing there.".into()),
        ),
        CallState::Offered => (
            format!("Someone at {name} wants to talk to you"),
            Some("If you accept, they can hear your microphone.".into()),
        ),
        CallState::On { microphone, .. } => {
            let title = match &own {
                // From the moment on which it can be.
                Microphone::Starting | Microphone::On => "Your microphone is on".into(),
                Microphone::Muted => "Your microphone is off".into(),
                Microphone::Broken(why) => format!("Your microphone is on, but they cannot hear you: {why}"),
            };
            let detail = match microphone {
                Microphone::Starting => Some(format!("The microphone at {name} is about to go on.")),
                Microphone::On => None,
                Microphone::Muted => Some("They have turned off their microphone.".into()),
                Microphone::Broken(why) => Some(format!("You cannot hear them: {why}.")),
            };
            (title, detail)
        }
    };
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(vec2(18.0, 18.0), egui::Sense::hover());
        let is_off =
            matches!(state, CallState::On { .. }) && matches!(own, Microphone::Muted | Microphone::Broken(_));
        let icon = if matches!(state, CallState::On { .. }) { icons::MICROPHONE } else { icons::PHONE };
        let color = if is_on { RECORDING } else { Color32::from_gray(190) };
        icons::paint(ui.painter(), rect, icon, color);
        if is_off {
            icons::cross_out(ui.painter(), rect, color, BACKGROUND);
        }
        ui.add(
            Label::new(RichText::new(title).font(medium(14.0)).color(Color32::WHITE))
                .wrap()
                .selectable(false),
        );
    });
    if let Some(detail) = detail {
        ui.add(Label::new(RichText::new(detail).color(Color32::from_gray(200))).wrap().selectable(false));
    }
    let colored =
        |text: &str, color| Button::new(RichText::new(text.to_owned()).color(Color32::WHITE)).fill(color);
    let mut answer = None;
    let mut add = |ui: &mut Ui, button: Button<'_>, meaning| {
        if ui.add(button).clicked() {
            answer = Some(meaning);
        }
    };
    ui.horizontal(|ui| match state {
        CallState::Off | CallState::Over(_) => {}
        CallState::Asking => add(ui, Button::new("Cancel"), Answer::End),
        CallState::Offered => {
            let wait = TOO_SOON.saturating_sub(since.elapsed());
            if !wait.is_zero() {
                ui.ctx().request_repaint_after(wait);
                ui.disable();
            }
            add(ui, colored("Accept", ACCEPT), Answer::Accept);
            add(ui, Button::new("Decline"), Answer::End);
        }
        CallState::On { .. } => {
            let is_muted = own == Microphone::Muted;
            let label = if is_muted { "Turn on microphone" } else { "Turn off microphone" };
            add(ui, Button::new(label), Answer::Mute(!is_muted));
            add(ui, colored("Hang up", HANG_UP), Answer::End);
        }
    });
    answer
}

/// Reasons start with a small letter, because they usually come after something else.
fn sentence(reason: &str) -> String {
    crate::app::sentence(reason.trim_end_matches('.'))
}
