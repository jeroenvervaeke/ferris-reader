//! The application state machine: an activity stack plus render policy.
//!
//! `App` is fully synchronous and deterministic. Shells feed it an
//! [`Event`], then present the frame: [`App::render_if_needed`] renders and
//! pushes to an [`EinkPanel`] (which may await real hardware busy waits);
//! headless tests can also inspect state between the two steps.
//!
//! The stack is a root activity plus a fixed-capacity overlay `Vec` — never
//! empty *by construction* (no runtime "stack never empty" checks), and
//! navigation never touches the heap (see the `activities` module docs for
//! why that matters on this hardware).

use alloc::vec::Vec;

use ferris_hal::{DeviceModel, EinkPanel, RefreshMode, Storage};

use crate::activities::ActivityState;
use crate::activity::{ActivityKind, Ctx, Event, Outcome};
use crate::framebuffer::FrameBuffer;
use crate::layout::Rect;
use crate::render::{execute, Dimensions, Element, RenderCtx};
use crate::settings::Settings;
use crate::ui::METRICS;

/// Deepest legal activity nesting (root + overlays). The C++ firmware's
/// deepest real flow is ~4 (home -> reader -> menu -> sub-dialog); 8 leaves
/// headroom and turns a runaway push loop into a visible dropped navigation
/// instead of memory growth.
pub const MAX_STACK_DEPTH: usize = 8;
const OVERLAY_DEPTH: usize = MAX_STACK_DEPTH - 1;

pub struct App {
    /// The device model. `Ctx` (which also carries a borrowed `Storage`) is
    /// rebuilt from this per event/render rather than stored — a mutable
    /// borrow can't live in the app across calls.
    model: DeviceModel,
    settings: Settings,
    /// Set when an activity committed new settings; cleared when the shell
    /// collects them via [`App::take_dirty_settings`].
    settings_dirty: bool,
    /// Consecutive Fast refreshes actually presented since the last
    /// ghost-clearing Full/Half — drives the refresh-frequency escalation.
    fast_streak: u8,
    /// The bottom of the stack. Kept separate from `overlay` so an empty
    /// stack is unrepresentable and popping the root is structurally a
    /// no-op.
    root: ActivityState,
    overlay: heapless::Vec<ActivityState, OVERLAY_DEPTH>,
    pending: Option<RefreshMode>,
}

impl App {
    /// `ctx` supplies the device model and the storage medium; `settings`
    /// is whatever the shell loaded from storage (or `Settings::default()`
    /// on first boot / corrupt blob). Storage is only borrowed to construct
    /// the root activity — the app never owns it (shells pass a fresh `Ctx`
    /// in per event and render).
    #[must_use]
    pub fn new(ctx: Ctx, settings: Settings) -> Self {
        let Ctx { model, storage } = ctx;
        Self {
            model,
            settings,
            settings_dirty: false,
            fast_streak: 0,
            root: ActivityState::create(ActivityKind::Boot, model, &settings, storage),
            overlay: heapless::Vec::new(),
            // The boot splash needs an initial full paint.
            pending: Some(RefreshMode::Full),
        }
    }

    /// The device model this app was built for.
    #[must_use]
    pub fn model(&self) -> DeviceModel {
        self.model
    }

    /// The live settings (already reflecting any in-session edits).
    #[must_use]
    pub fn settings(&self) -> Settings {
        self.settings
    }

    /// If settings changed since the last call, hand them over for
    /// persistence. Shells call this after each event; writes are
    /// change-guarded by construction because activities only emit
    /// `UpdateSettings` on an actual value change.
    #[must_use]
    pub fn take_dirty_settings(&mut self) -> Option<Settings> {
        if self.settings_dirty {
            self.settings_dirty = false;
            Some(self.settings)
        } else {
            None
        }
    }

    fn top(&self) -> &ActivityState {
        self.overlay.last().unwrap_or(&self.root)
    }

    fn top_mut(&mut self) -> &mut ActivityState {
        self.overlay.last_mut().unwrap_or(&mut self.root)
    }

    /// Name of the activity currently on top of the stack (for tests and
    /// debug output).
    #[must_use]
    pub fn current_activity(&self) -> &'static str {
        self.top().name()
    }

    #[must_use]
    pub fn stack_depth(&self) -> usize {
        1 + self.overlay.len()
    }

    /// Feed one event through the active activity and apply any navigation.
    /// Every navigation repaints with a Fast differential, same as an
    /// in-screen update: on the X3 the Half "scrub" waveform is a
    /// full-screen repaint that measures ~2-3s (as slow as a Full flash),
    /// so paying it on every screen change makes the whole UI crawl. Fast
    /// can carry faint ghosting from the outgoing screen, but the
    /// refresh-frequency policy (every Nth consecutive Fast escalates to a
    /// Full flash — navigations now count toward that streak too) clears it
    /// within a few operations. A no-op event costs nothing. `storage` is
    /// the user-visible file store, passed through to activities that
    /// browse or persist there.
    pub fn handle_event(&mut self, event: Event, storage: &mut dyn Storage) {
        // Physical→logical front-button remap, applied once here so every
        // activity only ever sees logical roles (the C++ firmware does the
        // same translation centrally in `MappedInputManager`) — except for
        // screens that opt into raw physical input (the remap wizard must
        // never be steered by the mapping it is editing).
        let event = match event {
            Event::Input(input) if !self.top().uses_physical_buttons() => {
                Event::Input(self.settings.map_input(input))
            }
            other => other,
        };
        // The reborrow lives only for on_event; `storage` is free again for
        // the create/persist paths in the arms below.
        let ctx = Ctx {
            model: self.model,
            storage: &mut *storage,
        };
        match self.top_mut().on_event(ctx, event) {
            Outcome::Stay(request) => self.request(request.mode()),
            Outcome::Push(kind) => {
                // A push beyond MAX_STACK_DEPTH is dropped on hardware — a
                // bounded, visible failure (nothing happens on screen)
                // instead of unbounded growth. The emulator's debug builds
                // turn it into a test failure so a runaway loop is caught.
                let pushed = self.overlay.push(ActivityState::create(
                    kind,
                    self.model,
                    &self.settings,
                    storage,
                ));
                debug_assert!(
                    pushed.is_ok(),
                    "activity stack overflow: navigation dropped"
                );
                if pushed.is_ok() {
                    self.request(Some(RefreshMode::Fast));
                }
            }
            Outcome::Pop => {
                // Popping with no overlay (i.e. at the root) is a no-op and
                // must not burn a refresh.
                if self.overlay.pop().is_some() {
                    self.request(Some(RefreshMode::Fast));
                }
            }
            Outcome::Replace(kind) => {
                *self.top_mut() = ActivityState::create(kind, self.model, &self.settings, storage);
                self.request(Some(RefreshMode::Fast));
            }
            Outcome::UpdateSettings(settings) => {
                self.settings = settings;
                self.settings_dirty = true;
                self.request(Some(RefreshMode::Fast));
            }
            Outcome::UpdateSettingsAndPop(settings) => {
                self.settings = settings;
                self.settings_dirty = true;
                if self.overlay.pop().is_some() {
                    // The revealed parent may display the settings (the
                    // Settings screen under the wizard) — re-sync its copy.
                    self.top_mut().on_settings_changed(settings);
                }
                self.request(Some(RefreshMode::Fast));
            }
        }
    }

    fn request(&mut self, mode: Option<RefreshMode>) {
        // Stronger pending refreshes are never downgraded: Full > Half > Fast.
        fn strength(mode: RefreshMode) -> u8 {
            match mode {
                RefreshMode::Fast => 0,
                RefreshMode::Half => 1,
                RefreshMode::Full => 2,
            }
        }
        self.pending = match (self.pending, mode) {
            (Some(a), Some(b)) => Some(if strength(a) >= strength(b) { a } else { b }),
            (a, b) => a.or(b),
        };
    }

    /// True if an event since the last render requested a screen update.
    #[must_use]
    pub fn needs_render(&self) -> bool {
        self.pending.is_some()
    }

    /// The current on-screen scene as structured [`Element`]s — the activity's
    /// own scene plus the button-sheet chrome, exactly what
    /// [`render_if_needed`](Self::render_if_needed) paints. Lets the serial
    /// debug channel dump the screen as data without scraping pixels. The list
    /// carries no clear element; `execute` clears to white before drawing.
    #[must_use]
    pub fn scene(&self, dimensions: Dimensions) -> Vec<Element<'_>> {
        let ctx = RenderCtx {
            model: self.model,
            dimensions,
        };
        // The activity lays itself out into the area between a top margin (so
        // titles clear the panel edge) and the button sheet, so it never has to
        // reserve either by hand; the sheet chrome is composed over the result.
        let body_rect = Rect {
            x: 0,
            y: METRICS.content_top as i32,
            w: dimensions.width,
            h: dimensions
                .height
                .saturating_sub(METRICS.sheet_height + METRICS.content_top),
        };
        let mut elements = Vec::new();
        self.top().scene(ctx).layout(body_rect, &mut elements);
        self.append_button_sheet(&mut elements, dimensions);
        elements
    }

    /// The active screen's widget tree, *before* layout — what
    /// [`scene`](Self::scene) lowers into positioned elements. The serial debug
    /// channel dumps this to inspect layout structure (nesting, spacing, per-node
    /// measure) rather than only the final positions. The tree is laid into the
    /// full width, so measures match what `scene` produces.
    #[must_use]
    pub fn widget_tree(&self, dimensions: Dimensions) -> crate::layout::Widget<'_> {
        let ctx = RenderCtx {
            model: self.model,
            dimensions,
        };
        self.top().scene(ctx)
    }

    /// Render the top activity and present it on the panel, if anything
    /// requested it. Returns the refresh mode used, if any; errors are the
    /// panel's transport errors.
    pub async fn render_if_needed<P: EinkPanel>(
        &mut self,
        fb: &mut FrameBuffer,
        panel: &mut P,
    ) -> Result<Option<RefreshMode>, P::Error> {
        // Note: `pending` is consumed before the panel push; a failed push
        // is a transport error the shell must handle (currently: log +
        // panic with backtrace during bring-up), not a state to retry from
        // here.
        let Some(mut mode) = self.pending.take() else {
            return Ok(None);
        };
        // Refresh-frequency policy (the C++ firmware's REFRESH_FREQUENCY
        // setting): fast differential updates accumulate ghosting, so the
        // Nth consecutive Fast is escalated to a FULL flash. Full, not the
        // Half scrub, on hardware evidence: the scrub drives pixels to
        // target but does not neutralize the charge the FAST turbo waveform
        // builds up, and the residue stays visible (observed on the X3 at
        // "every 5"). Only Full's white-baseline pass + settle refresh
        // actually clears it — which is also exactly what the C++ firmware
        // uses this setting for. Counted on presented frames, not requests,
        // so coalesced requests don't inflate the streak.
        if mode == RefreshMode::Fast {
            self.fast_streak += 1;
            if self.fast_streak >= self.settings.refresh_frequency.updates() {
                mode = RefreshMode::Full;
            }
        }
        if mode != RefreshMode::Fast {
            self.fast_streak = 0;
        }
        // The whole frame is one element list: the activity's own scene, then
        // the button-sheet chrome on top. `execute` is the only place it
        // touches pixels.
        let (width, height) = fb.size();
        let dimensions = Dimensions { width, height };
        let elements = self.scene(dimensions);
        execute(&elements, fb);
        panel.push_frame(fb.packed(), mode).await?;
        Ok(Some(mode))
    }

    /// Button-sheet chrome: the activity declares logical labels, the app
    /// places each on the physical button currently holding that role (or
    /// literally, for physical-input screens) and appends the tab commands.
    /// All-`None` (boot splash) appends nothing.
    fn append_button_sheet<'a>(&'a self, elements: &mut Vec<Element<'a>>, dimensions: Dimensions) {
        let labels = self.top().button_labels();
        if labels == crate::activity::ButtonLabels::NONE {
            return;
        }
        let mut physical: [Option<&str>; 4] = [None; 4];
        let roles = [
            (ferris_hal::Button::Back, labels.back),
            (ferris_hal::Button::Confirm, labels.confirm),
            (ferris_hal::Button::Left, labels.left),
            (ferris_hal::Button::Right, labels.right),
        ];
        let physical_mode = self.top().uses_physical_buttons();
        for (role, label) in roles {
            let Some(label) = label else { continue };
            let position = if physical_mode {
                role
            } else {
                self.settings.front_buttons.position_of(role)
            };
            if let Some(i) = crate::settings::FRONT_POSITIONS
                .iter()
                .position(|&p| p == position)
            {
                physical[i] = Some(label);
            }
        }
        crate::ui::widgets::sheet(elements, self.model, physical, dimensions);
    }
}
