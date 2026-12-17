//! Gives a window the height its content needs, for the info and setup
//! windows: they open at a fixed size and then grow or shrink to their
//! content, from a least height up to a greatest one (and the screen);
//! what does not fit there scrolls.

use eframe::egui;

/// Room left between the window and the edges of the screen.
const SCREEN_MARGIN: f32 = 80.0;

/// What a window was last sized for.
pub struct Fit {
    min: f32,
    max: f32,
    /// The height of the content and of what surrounds its view the window
    /// was last sized for.
    fitted_for: (f32, f32),
    /// The height the window asked for and has not got yet.
    asked: Option<f32>,
}

impl Fit {
    /// Heights from `min` up to `max`.
    pub const fn new(min: f32, max: f32) -> Self {
        Fit {
            min,
            max,
            fitted_for: (0.0, 0.0),
            asked: None,
        }
    }

    /// The height the window asked for and has not got yet.
    pub fn asked(&self) -> Option<f32> {
        self.asked
    }

    /// Gives the window the height its content needs when the height of
    /// the content, shown in a `view` that high, or of the panels around it
    /// changed, so it neither leaves room below nor scrolls. A height the
    /// user gives the window holds until then.
    pub fn fit(&mut self, ctx: &egui::Context, view: f32, content: f32) {
        let screen = ctx.content_rect();
        let differs = |a: f32, b: f32| (a - b).abs() >= 1.0;
        if self.asked.is_some_and(|a| !differs(a, screen.height())) {
            self.asked = None;
        }
        let around = screen.height() - view;
        let (was_content, was_around) = self.fitted_for;
        if (content - was_content).abs() < 0.5 && (around - was_around).abs() < 0.5 {
            return;
        }
        self.fitted_for = (content, around);
        let max = ctx
            .input(|i| i.viewport().monitor_size)
            .map_or(self.max, |m| self.max.min(m.y - SCREEN_MARGIN))
            .max(self.min);
        let height = (around + content).ceil().clamp(self.min, max);
        // A height asked for in an earlier frame may not have come yet.
        let now = self.asked.unwrap_or(screen.height());
        if differs(height, now) {
            self.asked = Some(height);
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                screen.width(),
                height,
            )));
        }
    }
}
