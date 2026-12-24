//! macOS: the rate an output device runs at (its nominal sample rate, as Audio MIDI Setup
//! shows it), and setting it.
//!
//! Core Audio runs each device at one rate for every app and converts anything else to
//! it. Bubble mixes at its own rate (48 kHz first, 44.1 kHz second) after converting its
//! files to that rate, so a device at another rate means a second conversion. To avoid it
//! Bubble sets the device to its own rate, as Audio MIDI Setup does. A device that does
//! not offer the rate is left as it was, and the interface warns.
//!
//! The same calls as the Windows module: `device_rates` gives (device rate, mix rate),
//! which on a Mac are the same, and `set_device_rate` returns them after the change.
//!
//! Also here, with the other Core Audio calls: `own_notice_thread`, without which none of
//! Core Audio's change notices (default output, device gone, rate, overload) reach Bubble.

use std::ffi::c_void;
use std::time::{Duration, Instant};

type ObjectId = u32;

#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}

/// AudioValueRange: a rate a device offers, or a span of them.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Range {
    min: f64,
    max: f64,
}

const fn fourcc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}
const SYSTEM_OBJECT: ObjectId = 1;
const TRANSLATE_UID: u32 = fourcc(b"uidd");
const NOMINAL_RATE: u32 = fourcc(b"nsrt");
const AVAILABLE_RATES: u32 = fourcc(b"nsr#");
const SCOPE_GLOBAL: u32 = fourcc(b"glob");
const UTF8: u32 = 0x0800_0100;

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyDataSize(
        id: ObjectId,
        a: *const Address,
        qsize: u32,
        q: *const c_void,
        size: *mut u32,
    ) -> i32;
    fn AudioObjectGetPropertyData(
        id: ObjectId,
        a: *const Address,
        qsize: u32,
        q: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> i32;
    fn AudioObjectSetPropertyData(
        id: ObjectId,
        a: *const Address,
        qsize: u32,
        q: *const c_void,
        size: u32,
        data: *const c_void,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithBytes(
        alloc: *const c_void,
        bytes: *const u8,
        n: isize,
        encoding: u32,
        external: u8,
    ) -> *const c_void;
    fn CFRelease(cf: *const c_void);
}

fn global(selector: u32) -> Address {
    Address {
        selector,
        scope: SCOPE_GLOBAL,
        element: 0,
    }
}

/// Gives CoreAudio its own thread for change notices, once. Without it CoreAudio sends
/// them through the main thread's run loop in a mode Bubble's window loop does not
/// run, so it never learnt of a new system default output: the default stayed the
/// device that was the default at start (checked 2026-12-20).
pub fn own_notice_thread() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let run_loop: *const c_void = std::ptr::null();
        // SAFETY: kAudioHardwarePropertyRunLoop takes a CFRunLoopRef; NULL asks
        // CoreAudio to make and run a thread of its own.
        let status = unsafe {
            AudioObjectSetPropertyData(
                SYSTEM_OBJECT,
                &global(fourcc(b"rnlp")),
                0,
                std::ptr::null(),
                std::mem::size_of::<*const c_void>() as u32,
                &run_loop as *const _ as *const c_void,
            )
        };
        // A failure leaves things as before (no notices); nothing else to do.
        let _ = status;
    });
}

/// The device with this unique id (what cpal reports as its id on a Mac).
fn device(uid: &str) -> Option<ObjectId> {
    // SAFETY: a CFString from UTF-8 bytes, released below.
    let s = unsafe {
        CFStringCreateWithBytes(std::ptr::null(), uid.as_ptr(), uid.len() as isize, UTF8, 0)
    };
    if s.is_null() {
        return None;
    }
    let (mut id, mut size) = (0 as ObjectId, std::mem::size_of::<ObjectId>() as u32);
    // SAFETY: the qualifier is a CFStringRef; the answer an AudioObjectID.
    let st = unsafe {
        AudioObjectGetPropertyData(
            SYSTEM_OBJECT,
            &global(TRANSLATE_UID),
            std::mem::size_of::<*const c_void>() as u32,
            &s as *const _ as *const c_void,
            &mut size,
            &mut id as *mut _ as *mut c_void,
        )
    };
    // SAFETY: created above.
    unsafe { CFRelease(s) };
    (st == 0 && id != 0).then_some(id)
}

fn nominal_rate(dev: ObjectId) -> Option<u32> {
    let mut rate = 0f64;
    let mut size = std::mem::size_of::<f64>() as u32;
    // SAFETY: the nominal rate is a Float64.
    let st = unsafe {
        AudioObjectGetPropertyData(
            dev,
            &global(NOMINAL_RATE),
            0,
            std::ptr::null(),
            &mut size,
            &mut rate as *mut f64 as *mut c_void,
        )
    };
    (st == 0 && rate > 0.0).then_some(rate.round() as u32)
}

/// The rates the device offers (each a single rate or a span).
fn available(dev: ObjectId) -> Vec<Range> {
    let a = global(AVAILABLE_RATES);
    let mut size = 0u32;
    // SAFETY: asks for the size of the list, then reads it into a buffer of that size.
    unsafe {
        if AudioObjectGetPropertyDataSize(dev, &a, 0, std::ptr::null(), &mut size) != 0 {
            return Vec::new();
        }
        let n = size as usize / std::mem::size_of::<Range>();
        let mut v = vec![Range::default(); n];
        if AudioObjectGetPropertyData(
            dev,
            &a,
            0,
            std::ptr::null(),
            &mut size,
            v.as_mut_ptr() as *mut c_void,
        ) != 0
        {
            return Vec::new();
        }
        v.truncate(size as usize / std::mem::size_of::<Range>());
        v
    }
}

/// The device's rate, twice (Core Audio has no separate mix rate).
pub fn device_rates(id: &str) -> Option<(u32, u32)> {
    let r = nominal_rate(device(id)?)?;
    Some((r, r))
}

/// Sets the device to `rate` and waits (at most a second, as cpal does when it opens a
/// stream) until it runs at it.
pub fn set_device_rate(id: &str, rate: u32) -> Result<(u32, u32), String> {
    let dev = device(id).ok_or("macOS did not find the device")?;
    let want = rate as f64;
    if !available(dev)
        .iter()
        .any(|r| r.min - 0.5 <= want && want <= r.max + 0.5)
    {
        return Err(format!("the device does not offer {rate} Hz"));
    }
    // SAFETY: the nominal rate is a Float64.
    let st = unsafe {
        AudioObjectSetPropertyData(
            dev,
            &global(NOMINAL_RATE),
            0,
            std::ptr::null(),
            std::mem::size_of::<f64>() as u32,
            &want as *const f64 as *const c_void,
        )
    };
    if st != 0 {
        return Err(format!("macOS refused {rate} Hz for this device ({st})"));
    }
    // Core Audio applies it a moment later.
    let start = Instant::now();
    while nominal_rate(dev) != Some(rate) && start.elapsed() < Duration::from_secs(1) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let now = nominal_rate(dev).ok_or("macOS did not give the device's rate")?;
    Ok((now, now))
}
