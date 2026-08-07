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
use esp_hal::timer::systimer::{SystemTimer, Unit};
use ferris_core::Rotation;
use ferris_hal::resume_counter_without_skipping_alarm;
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
    pub fn capture(activity: &str, rotation: Rotation) -> Self {
        let activity = match activity {
            "library" => ResumeActivity::Library,
            "recent-books" => ResumeActivity::RecentBooks,
            "settings" | "remap" | "set-clock" => ResumeActivity::Settings,
            "developer" => ResumeActivity::DeveloperSettings,
            "about" => ResumeActivity::About,
            "reader" => ResumeActivity::Reader,
            _ => ResumeActivity::Home,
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
/// SystemTimer is advanced by the interval it stopped during light sleep so
/// Embassy deadlines remain monotonic and fire immediately when due.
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
            let rtc_before = rtc.time_since_power_up();
            let systimer_before = SystemTimer::unit_value(Unit::Unit0);
            rtc.sleep_light(&[&timer]);
            let rtc_ticks = rtc
                .time_since_power_up()
                .saturating_sub(rtc_before)
                .as_micros()
                .saturating_mul(SystemTimer::ticks_per_second())
                / 1_000_000;
            let systimer_after = SystemTimer::unit_value(Unit::Unit0);
            let systimer_ticks = systimer_after.wrapping_sub(systimer_before) & SYSTIMER_MASK;
            let missing = rtc_ticks.saturating_sub(systimer_ticks);
            let alarm = systimer_alarm0_target();
            // The target comparator only fires when the counter reaches the
            // target. Do not jump past the pending RTOS/Embassy alarm: stop one
            // tick before it and let hardware deliver the interrupt normally.
            let resumed = resume_counter_without_skipping_alarm(
                systimer_after,
                missing,
                alarm,
                SYSTIMER_MASK,
            );
            unsafe {
                SystemTimer::set_unit_value(Unit::Unit0, resumed);
            }
            LIGHT_SLEEP_COUNT.fetch_add(1, Ordering::Relaxed);
        });
    }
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
