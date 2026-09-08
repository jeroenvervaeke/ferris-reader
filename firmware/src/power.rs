//! ESP32-C3 low-power policy: transparent idle light sleep and Power-button
//! deep sleep with a tiny RTC-retained resume token.

use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;

use critical_section::Mutex;
use esp_hal::gpio::RtcPinWithResistors;
use esp_hal::peripherals::LPWR;
use esp_hal::rtc_cntl::sleep::{RtcioWakeupSource, TimerWakeupSource, WakeupLevel};
use esp_hal::rtc_cntl::{Rtc, SocResetReason};
use esp_hal::timer::systimer::{SystemTimer, Unit, UnitConfig};
use ferris_core::activity::ActivityTag;
use ferris_core::Rotation;
use ferris_hal::{counter_words, resume_counter_without_skipping_alarm, uart_tx_idle};
use portable_atomic::AtomicU32;

const LIGHT_SLEEP_SLICE: Duration = Duration::from_millis(15);
const USB_DISCONNECT_POLLS: u32 = 8;
const SYSTIMER_MASK: u64 = (1 << 52) - 1;
const RESUME_MAGIC: u32 = 0x4652_5000;
const RESUME_MASK: u32 = 0xffff_f000;

static RTC: Mutex<RefCell<Option<Rtc<'static>>>> = Mutex::new(RefCell::new(None));
static LIGHT_SLEEP_ALLOWED: AtomicBool = AtomicBool::new(false);
static LIGHT_SLEEP_COUNT: AtomicU32 = AtomicU32::new(0);
static USB_LAST_FRAME: AtomicU32 = AtomicU32::new(u32::MAX);
static USB_UNCHANGED_POLLS: AtomicU32 = AtomicU32::new(0);

#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut RESUME_WORD: u32 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeActivity {
    Home = 0,
    Library = 1,
    RecentBooks = 2,
    Settings = 3,
    DeveloperSettings = 4,
    About = 5,
    Reader = 6,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResumeState {
    pub activity: ResumeActivity,
    pub rotation: Rotation,
}

impl ResumeState {
    /// Map the live screen to its wake-up screen. Exhaustive over
    /// [`ActivityTag`], so a new core screen fails this build until it says
    /// where it resumes (the old `name()`-string match silently fell back to
    /// Home).
    pub fn capture(activity: ActivityTag, rotation: Rotation) -> Self {
        let activity = match activity {
            ActivityTag::Library => ResumeActivity::Library,
            ActivityTag::RecentBooks => ResumeActivity::RecentBooks,
            // Sub-screens of Settings resume at Settings.
            ActivityTag::Settings | ActivityTag::ButtonRemap | ActivityTag::SetClock => {
                ResumeActivity::Settings
            }
            ActivityTag::DeveloperSettings => ResumeActivity::DeveloperSettings,
            ActivityTag::About => ResumeActivity::About,
            ActivityTag::Reader => ResumeActivity::Reader,
            // Transient/debug screens wake at Home.
            ActivityTag::Boot | ActivityTag::Home | ActivityTag::GrayCard => ResumeActivity::Home,
        };
        Self { activity, rotation }
    }

    fn encode(self) -> u32 {
        RESUME_MAGIC | ((self.activity as u32) << 2) | rotation_code(self.rotation)
    }

    fn decode(word: u32) -> Option<Self> {
        if word & RESUME_MASK != RESUME_MAGIC {
            return None;
        }
        let activity = match (word >> 2) & 0x0f {
            0 => ResumeActivity::Home,
            1 => ResumeActivity::Library,
            2 => ResumeActivity::RecentBooks,
            3 => ResumeActivity::Settings,
            4 => ResumeActivity::DeveloperSettings,
            5 => ResumeActivity::About,
            6 => ResumeActivity::Reader,
            _ => return None,
        };
        let rotation = match word & 0x03 {
            0 => Rotation::Portrait,
            1 => Rotation::PortraitInverted,
            2 => Rotation::LandscapeCcw,
            3 => Rotation::LandscapeCw,
            _ => unreachable!(),
        };
        Some(Self { activity, rotation })
    }
}

const fn rotation_code(rotation: Rotation) -> u32 {
    match rotation {
        Rotation::Portrait => 0,
        Rotation::PortraitInverted => 1,
        Rotation::LandscapeCcw => 2,
        Rotation::LandscapeCw => 3,
    }
}

/// Install the RTC used by both sleep modes and consume any deep-sleep token.
pub fn init(lpwr: LPWR<'static>) -> (Option<ResumeState>, bool) {
    let deep_wakeup = esp_hal::system::reset_reason() == Some(SocResetReason::CoreDeepSleep);
    let word = unsafe { (&raw const RESUME_WORD).read_volatile() };
    unsafe { (&raw mut RESUME_WORD).write_volatile(0) };
    critical_section::with(|cs| RTC.borrow_ref_mut(cs).replace(Rtc::new(lpwr)));
    (
        deep_wakeup.then(|| ResumeState::decode(word)).flatten(),
        deep_wakeup,
    )
}

pub fn set_light_sleep_allowed(allowed: bool) {
    LIGHT_SLEEP_ALLOWED.store(allowed, Ordering::Relaxed);
}

#[must_use]
pub fn light_sleep_count() -> u32 {
    LIGHT_SLEEP_COUNT.load(Ordering::Relaxed)
}

/// RTOS idle hook. A short RTC timer keeps the ADC-ladder sampling cadence;
/// SystemTimer is stopped explicitly around light sleep, then advanced by the
/// RTC interval so Embassy deadlines remain monotonic and fire when due.
pub extern "C" fn idle_hook() -> ! {
    loop {
        // USB Serial/JTAG loses its PHY in light sleep. An attached host is
        // supplying power anyway, so preserve the debug/flash connection and
        // reserve light sleep for the battery-powered case.
        if !LIGHT_SLEEP_ALLOWED.load(Ordering::Relaxed) || usb_attached() {
            esp_hal::interrupt::wait_for_interrupt();
            continue;
        }
        critical_section::with(|cs| {
            if !LIGHT_SLEEP_ALLOWED.load(Ordering::Relaxed) {
                return;
            }
            let mut rtc = RTC.borrow_ref_mut(cs);
            let rtc = rtc.as_mut().expect("RTC initialized before scheduler");
            let timer = TimerWakeupSource::new(LIGHT_SLEEP_SLICE);

            wait_for_uart0_idle();
            let rtc_before = rtc.time_since_power_up();
            let systimer_before = SystemTimer::unit_value(Unit::Unit0);
            let alarm = systimer_alarm0_target();
            // ESP32-C3 cannot reliably stall SYSTIMER when light sleep powers
            // down XTAL. Snapshot it before stopping it: a stopped unit cannot
            // complete the value-latch handshake used by `unit_value`.
            unsafe {
                SystemTimer::configure_unit(Unit::Unit0, UnitConfig::Disabled);
            }
            rtc.sleep_light(&[&timer]);
            let rtc_ticks = rtc
                .time_since_power_up()
                .saturating_sub(rtc_before)
                .as_micros()
                .saturating_mul(SystemTimer::ticks_per_second())
                / 1_000_000;
            // The target comparator only fires when the counter reaches the
            // target. Do not jump past the pending RTOS/Embassy alarm: stop one
            // tick before it and let hardware deliver the interrupt normally.
            let resumed = resume_counter_without_skipping_alarm(
                systimer_before,
                rtc_ticks,
                alarm,
                SYSTIMER_MASK,
            );
            unsafe {
                set_systimer_unit0_value(resumed);
                SystemTimer::configure_unit(Unit::Unit0, UnitConfig::Enabled);
            }
            LIGHT_SLEEP_COUNT.fetch_add(1, Ordering::Relaxed);
        });
    }
}

/// Drain ROM logging before sleep. esp-hal 1.1.1 omits the UART suspend step;
/// sleeping with queued bytes can leave a full FIFO and idle transmitter, so
/// the next battery-mode log blocks forever in `uart_tx_one_char`.
fn wait_for_uart0_idle() {
    let uart = esp_hal::peripherals::UART0::regs();
    while !uart_tx_idle(
        uart.status().read().txfifo_cnt().bits(),
        uart.fsm_status().read().st_utx_out().bits(),
    ) {
        core::hint::spin_loop();
    }
}

/// Reload Unit0 without esp-hal 1.1.1's high-word shift bug. That release
/// writes `(value << 32) as u32`, resetting the high word to zero and making
/// Embassy's alarms unreachable after the first 32-bit boundary (~4m28s).
unsafe fn set_systimer_unit0_value(value: u64) {
    let systimer = esp_hal::peripherals::SYSTIMER::regs();
    let load = systimer.unitload(0);
    let (high, low) = counter_words(value);
    load.hi().write(|w| w.load_hi().set(high));
    load.lo().write(|w| w.load_lo().set(low));
    systimer.unit_load(0).write(|w| w.load().set_bit());
}

fn systimer_alarm0_target() -> u64 {
    let target = esp_hal::peripherals::SYSTIMER::regs().trgt(0);
    (u64::from(target.hi().read().hi().bits()) << 32) | u64::from(target.lo().read().lo().bits())
}

/// Whether USB SOF traffic still indicates an attached host.
pub fn usb_attached() -> bool {
    let usb = esp_hal::peripherals::USB_DEVICE::regs();
    let frame = u32::from(usb.fram_num().read().sof_frame_index().bits());
    if USB_LAST_FRAME.swap(frame, Ordering::Relaxed) != frame {
        USB_UNCHANGED_POLLS.store(0, Ordering::Relaxed);
        return true;
    }

    // A raw SOF bit can be cleared by the ROM logger between idle-hook calls.
    // Keep USB awake until the frame counter has stayed still for ~120 ms.
    let unchanged = USB_UNCHANGED_POLLS.load(Ordering::Relaxed);
    if unchanged < USB_DISCONNECT_POLLS {
        USB_UNCHANGED_POLLS.store(unchanged + 1, Ordering::Relaxed);
        true
    } else {
        false
    }
}

/// Persist the route token and enter deep sleep. GPIO3 is the active-low
/// Power button and an RTC-capable pin on ESP32-C3.
pub fn enter_deep_sleep(state: ResumeState) -> ! {
    set_light_sleep_allowed(false);
    critical_section::with(|cs| {
        unsafe { (&raw mut RESUME_WORD).write_volatile(state.encode()) };
        // SAFETY: the input task owns the ordinary GPIO handle, but cannot run
        // inside this critical section; deep sleep never returns to either one.
        let mut power = unsafe { esp_hal::peripherals::GPIO3::steal() };
        let wakeup_pins: &mut [(&mut dyn RtcPinWithResistors, WakeupLevel)] =
            &mut [(&mut power, WakeupLevel::Low)];
        let wake = RtcioWakeupSource::new(wakeup_pins);
        RTC.borrow_ref_mut(cs)
            .as_mut()
            .expect("RTC initialized before scheduler")
            .sleep_deep(&[&wake]);
    })
}
