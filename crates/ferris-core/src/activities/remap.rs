//! Front-button remap wizard, the C++ `ButtonRemapActivity` flow:
//!
//! Every role starts unassigned; the highlighted row is the role being
//! assigned; pressing any *raw physical* front button assigns it (a button
//! already holding another role is rejected with a banner); after the
//! fourth assignment the mapping saves and the wizard exits. Side Up
//! resets to the default mapping and exits; side Down cancels.
//!
//! Raw [`Event::PhysicalInput`] capture is the load-bearing part: the wizard
//! must never be steered by the mapping it is editing.

use alloc::borrow::Cow;
use alloc::vec::Vec;

use ferris_hal::{Button, InputEvent};

use crate::activity::{Activity, ButtonLabels, Ctx, Event, Outcome, RenderRequest, SideButtons};
use crate::layout::Widget;
use crate::render::RenderCtx;
use crate::settings::{FrontButtonMap, Settings, FRONT_POSITIONS};
use crate::ui::{widgets, METRICS};

/// The logical roles being assigned, in wizard step order (same order as
/// the C++ wizard).
const ROLES: [Button; 4] = [Button::Back, Button::Confirm, Button::Left, Button::Right];

fn role_name(role: Button) -> &'static str {
    match role {
        Button::Back => "Back",
        Button::Confirm => "Confirm",
        Button::Left => "Left",
        Button::Right => "Right",
        // Unreachable for front roles; keep total.
        Button::Up | Button::Down | Button::Power => "?",
    }
}

/// Index of a physical front button in hardware order.
fn position_index(physical: Button) -> Option<usize> {
    FRONT_POSITIONS.iter().position(|&p| p == physical)
}

pub struct ButtonRemapActivity {
    settings: Settings,
    /// Physical button assigned to each role, in `ROLES` order.
    assigned: [Option<Button>; 4],
    /// Next role to assign (index into `ROLES`); 4 = done (never observable,
    /// the wizard exits on completion).
    step: usize,
    /// Sticky "already assigned" banner; cleared by the next press
    /// (the C++ one uses a 1.5s timer — the core has no clock, and
    /// clearing on the next interaction reads the same on glass).
    error: bool,
}

impl ButtonRemapActivity {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            assigned: [None; 4],
            step: 0,
            error: false,
        }
    }

    /// The role a physical button is (tentatively) assigned to.
    fn role_of(&self, physical: Button) -> Option<Button> {
        self.assigned
            .iter()
            .zip(ROLES)
            .find_map(|(&held, role)| (held == Some(physical)).then_some(role))
    }

    fn capture(&mut self, physical: Button) -> Outcome {
        let already_taken = self.role_of(physical).is_some();
        self.error = already_taken;
        if already_taken {
            return Outcome::Stay(RenderRequest::Fast);
        }
        if let Some(slot) = self.assigned.get_mut(self.step) {
            *slot = Some(physical);
        }
        self.step += 1;
        if self.step < ROLES.len() {
            return Outcome::Stay(RenderRequest::Fast);
        }
        // All four assigned: assemble the mapping and commit.
        self.commit()
    }

    /// Assemble the four assignments into a physical-order role permutation and
    /// commit it (settings update + pop). Called once the final role is assigned.
    fn commit(&self) -> Outcome {
        let mut roles = FRONT_POSITIONS;
        for (role, physical) in ROLES.iter().zip(self.assigned) {
            // Slots are all Some once step reaches ROLES.len(); the
            // unwrap_or keeps this total without a panic path.
            let physical = physical.unwrap_or(*role);
            if let Some(slot) = position_index(physical).and_then(|i| roles.get_mut(i)) {
                *slot = *role;
            }
        }
        let mut settings = self.settings;
        // Four distinct physical buttons carrying four distinct roles is a
        // permutation by construction; fall back to default defensively.
        settings.front_buttons = FrontButtonMap::new(roles).unwrap_or_default();
        Outcome::UpdateSettingsAndPop(settings)
    }
}

impl Activity for ButtonRemapActivity {
    fn name(&self) -> &'static str {
        "remap"
    }

    fn on_event(&mut self, _ctx: Ctx, event: Event) -> Outcome {
        match event {
            Event::PhysicalInput(InputEvent::Press(
                physical @ (Button::Back | Button::Confirm | Button::Left | Button::Right),
            )) => self.capture(physical),
            // Side Up: reset mapping to defaults and exit (quick recovery,
            // as in the C++ wizard).
            Event::PhysicalInput(InputEvent::Press(Button::Up)) => {
                let mut settings = self.settings;
                settings.front_buttons = FrontButtonMap::default();
                Outcome::UpdateSettingsAndPop(settings)
            }
            // Side Down: cancel without changing anything.
            Event::PhysicalInput(InputEvent::Press(Button::Down)) => Outcome::Pop,
            _ => Outcome::Stay(RenderRequest::None),
        }
    }

    fn scene(&self, ctx: RenderCtx) -> Widget<'_> {
        let side_inset = METRICS.side_button_depth as i32;
        let content_w = ctx
            .dimensions
            .width
            .saturating_sub(2 * (METRICS.margin as u32 + METRICS.side_button_depth));
        let mut body: Vec<Widget<'_>> = Vec::new();
        if body.try_reserve_exact(6).is_err() {
            return Widget::Skip;
        }

        // Role table; the row being assigned gets the highlight.
        for (i, role) in ROLES.iter().enumerate() {
            let value = match self.assigned.get(i).copied().flatten() {
                // Show which physical position took the role, by its
                // position in the row of four.
                Some(physical) => match position_index(physical) {
                    Some(0) => "button 1",
                    Some(1) => "button 2",
                    Some(2) => "button 3",
                    _ => "button 4",
                },
                None => "unassigned",
            };
            body.push(widgets::list_row(
                Cow::Borrowed(role_name(*role)),
                value,
                i == self.step,
                content_w,
            ));
        }

        // Prompt (or the duplicate-press error, in its place) under the table.
        let prompt = if self.error {
            "Already assigned - pick another button"
        } else {
            "Press a front button for each role"
        };
        body.push(Widget::Spacer { height: 20 });
        body.push(widgets::note(prompt));

        let mut framed = Vec::new();
        if framed.try_reserve_exact(1).is_err() {
            return Widget::Skip;
        }
        framed.push(Widget::Column {
            spacing: 0,
            main_align: crate::layout::MainAlign::Start,
            inset: side_inset,
            children: body,
        });
        widgets::screen("Remap Front Buttons", framed)
    }

    /// Live preview: in physical mode these fields are read as physical
    /// positions, so each tab shows the role its button now holds.
    fn button_labels(&self) -> ButtonLabels {
        let label = |physical| self.role_of(physical).map(role_name);
        ButtonLabels {
            back: label(Button::Back),
            confirm: label(Button::Confirm),
            left: label(Button::Left),
            right: label(Button::Right),
        }
    }

    fn side_buttons(&self) -> SideButtons {
        SideButtons {
            left: Some("Reset"),
            right: Some("Cancel"),
        }
    }
}
