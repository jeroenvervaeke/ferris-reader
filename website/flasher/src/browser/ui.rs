use wasm_bindgen::JsCast;
use web_sys::{Document, HtmlButtonElement, HtmlElement, HtmlProgressElement};

use super::js::window;
use crate::{FlashResult, Progress};

/// Shown when the chooser closes without a port. The browser rejects it the
/// same way whether the reader was cancelled or was never listed, so this has
/// to serve both: check the ordinary cause first, then the one that is specific
/// to these readers.
const EMPTY_CHOOSER: &str = "Cancelled safely. Nothing was written. If your reader wasn't listed, check it is connected with a USB-C data cable; if it is, press Reset and hold the power button for 3-5 seconds to wake it, then try again.";

#[derive(Clone)]
pub(super) struct Ui {
    document: Document,
    pub(super) button: HtmlButtonElement,
}

impl Ui {
    pub(super) fn new() -> FlashResult<Self> {
        let document = window()
            .document()
            .ok_or_else(|| "The installer page is unavailable.".to_owned())?;
        let button = document
            .get_element_by_id("flash-action")
            .ok_or_else(|| "The install button is missing.".to_owned())?
            .dyn_into::<HtmlButtonElement>()
            .map_err(|_| "The install button is invalid.".to_owned())?;
        Ok(Self { document, button })
    }

    pub(super) fn ready(&self) {
        self.button.set_disabled(false);
        self.button
            .set_text_content(Some("Choose reader & install  →"));
        self.state("READY");
        self.step(1, "ready", "AVAILABLE", "Web Serial ready");
        self.message("Choose your reader when it is attached with a USB-C data cable.");
    }

    pub(super) fn unsupported(&self, reason: &str) {
        self.button.set_disabled(true);
        self.button.set_text_content(Some("Browser unsupported"));
        self.state("UNAVAILABLE");
        self.step(1, "error", "BLOCKED", "Browser check failed");
        self.message(reason);
    }

    pub(super) fn begin(&self) {
        self.button.set_disabled(true);
        self.button.set_text_content(Some("Select reader…"));
        let flasher = self.element("flasher");
        flasher.set_attribute("aria-busy", "true").ok();
        flasher.remove_attribute("data-state").ok();
        self.state("SELECT DEVICE");
        self.step(2, "active", "NEXT", "Waiting for device permission");
        self.step(3, "muted", "LOCKED", "No firmware writes yet");
        self.message("Select your X3 or X4 in the browser prompt.");
        self.hide_progress();
    }

    pub(super) fn loading_release(&self) {
        self.button.set_text_content(Some("Checking release…"));
        self.state("PREPARING");
        self.step(2, "active", "SELECTED", "Device permission granted");
        self.message("Loading the released firmware manifest…");
    }

    pub(super) fn checking(&self) {
        self.button.set_text_content(Some("Checking reader…"));
        self.state("READ-ONLY CHECK");
        self.step(
            2,
            "active",
            "CHECKING",
            "Reading chip security and recovery layout",
        );
        self.step(
            3,
            "done",
            "VERIFIED",
            "Release checksum and identity verified",
        );
        self.message("The installer is checking compatibility. Nothing is being written.");
    }

    pub(super) fn downloading(&self, version: &str) {
        self.step(
            2,
            "active",
            "SELECTED",
            "Device permission granted; recovery has not started",
        );
        self.step(3, "active", "CHECKING", "Downloading the released firmware");
        self.state("VERIFYING RELEASE");
        self.button.set_text_content(Some("Verifying release…"));
        self.message(&format!(
            "Downloading and checking release {version} before any firmware is written…"
        ));
    }

    pub(super) fn installing(&self, total: usize) {
        self.button.set_text_content(Some("Do not disconnect"));
        self.state("WRITING");
        self.step(3, "active", "0%", "Writing the inactive recovery slot");
        let progress = self.progress_element();
        progress.set_max(total as f64);
        progress.set_value(0.0);
        progress.remove_attribute("hidden").ok();
        self.message(
            "Release size and SHA-256 verified. Installing to the inactive recovery slot…",
        );
    }

    pub(super) fn progress(&self, progress: Progress) {
        match progress {
            Progress::Writing { written, total } => {
                let percent = written.saturating_mul(100) / total.max(1);
                self.progress_element().set_value(written as f64);
                self.step(
                    3,
                    "active",
                    &format!("{percent}%"),
                    "Writing the inactive recovery slot",
                );
                self.element("flash-progress-label")
                    .set_text_content(Some(&format!("{written} / {total} bytes")));
            }
            Progress::Verifying => {
                self.state("VERIFYING");
                self.step(
                    3,
                    "active",
                    "VERIFY",
                    "Comparing the on-device image checksum",
                );
                self.message("Write complete. Verifying every byte before changing the boot slot…");
            }
            Progress::Activating => {
                self.state("ACTIVATING");
                self.step(3, "active", "FINAL", "Selecting the verified recovery slot");
                self.message("Verification passed. Selecting the new firmware for the next boot…");
            }
        }
    }

    pub(super) fn boot_verifying(&self) {
        self.hide_progress();
        self.button.set_text_content(Some("Verifying startup…"));
        self.state("BOOT VERIFY");
        self.step(
            3,
            "active",
            "BOOT",
            "Restarting and checking the exact firmware identity",
        );
        self.message("Waiting for the reader to boot and report the verified release identity…");
    }

    pub(super) fn confirming(&self) {
        self.hide_progress();
        self.button.set_text_content(Some("Confirming firmware…"));
        self.state("CONFIRMING");
        self.step(3, "active", "CONFIRM", "Marking the verified boot as valid");
        self.message("The verified firmware booted successfully. Confirming its OTA record…");
    }

    pub(super) fn complete(&self) {
        self.button.set_disabled(false);
        self.button.set_text_content(Some("Install again  →"));
        let flasher = self.element("flasher");
        flasher.set_attribute("aria-busy", "false").ok();
        flasher.set_attribute("data-state", "complete").ok();
        self.state("COMPLETE");
        self.step(3, "done", "DONE", "Booted with the exact verified identity");
        self.message("Ferris Reader is installed. If startup fails, reconnect here to reinstall; the previous slot was preserved.");
    }

    pub(super) fn fail(&self, error: &str) {
        self.button.set_disabled(false);
        self.button.set_text_content(Some("Try again  →"));
        let flasher = self.element("flasher");
        flasher.set_attribute("aria-busy", "false").ok();
        flasher.set_attribute("data-state", "error").ok();
        self.state("INCOMPLETE");
        self.step(3, "error", "STOPPED", "Installation did not reach COMPLETE");
        self.message(error);
    }

    pub(super) fn cancelled(&self) {
        self.hide_progress();
        self.button.set_disabled(false);
        self.button
            .set_text_content(Some("Choose reader & install  →"));
        let flasher = self.element("flasher");
        flasher.set_attribute("aria-busy", "false").ok();
        flasher.remove_attribute("data-state").ok();
        self.state("READY");
        self.step(2, "ready", "WAITING", "USB-C data cable · unlocked reader");
        self.step(3, "muted", "LOCKED", "No firmware was written");
        // The browser rejects the chooser the same way whether the reader was
        // cancelled or was never listed, so this has to serve both. A reader
        // running stock firmware stops presenting its USB interface after being
        // flashed and only comes back once it is woken by hand, which is the
        // one case where an empty chooser is not simply a missing cable.
        self.message(EMPTY_CHOOSER);
    }

    fn state(&self, text: &str) {
        self.element("flash-state").set_text_content(Some(text));
    }

    fn step(&self, number: u8, class_name: &str, status: &str, detail: &str) {
        let step = self.element(&format!("flash-step-{number}"));
        step.set_class_name(&format!("flash-step {class_name}"));
        self.element(&format!("flash-step-{number}-status"))
            .set_text_content(Some(status));
        self.element(&format!("flash-step-{number}-detail"))
            .set_text_content(Some(detail));
    }

    fn message(&self, text: &str) {
        self.element("flash-message").set_text_content(Some(text));
    }

    fn hide_progress(&self) {
        self.progress_element().set_attribute("hidden", "").ok();
        self.element("flash-progress-label").set_text_content(None);
    }

    fn progress_element(&self) -> HtmlProgressElement {
        self.element("flash-progress")
            .dyn_into::<HtmlProgressElement>()
            .expect("flash progress must be a progress element")
    }

    fn element(&self, id: &str) -> HtmlElement {
        self.document
            .get_element_by_id(id)
            .unwrap_or_else(|| panic!("missing #{id}"))
            .dyn_into::<HtmlElement>()
            .unwrap_or_else(|_| panic!("#{id} must be an HTML element"))
    }
}
