//! The system's own volume and mute for an output device, and setting them to full.
//!
//! Bubble's levels are only what they say when the system passes its audio on
//! unchanged: the device's volume at full (0 dB) and not muted. Someone pressing a
//! volume key, or another app, can leave it lower, so Bubble checks the devices it
//! opens and offers to set them to full.
//! Devices with no volume control of their own (many interfaces, HDMI, Dante Virtual
//! Soundcard) have nothing to check.
//!
//! Windows: the endpoint volume (Sound settings' level for the device), by the endpoint
//! id cpal gives. macOS: the device's output volume (main and per channel, as Audio
//! MIDI Setup shows them), by the device UID cpal gives.

/// What the system does to a device's audio.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DeviceVolume {
    /// The lowest level of the device's volume controls, 0.0 to 1.0.
    pub scalar: f32,
    /// The same in dB, when the system says (0 dB is full).
    pub db: Option<f32>,
    pub muted: bool,
}

impl DeviceVolume {
    /// At full and not muted: Bubble's audio passes unchanged.
    pub fn is_full(&self) -> bool {
        !self.muted && self.scalar >= 0.999 && self.db.is_none_or(|d| d > -0.05)
    }

    /// "-12 dB", "-12 dB, muted", "muted".
    pub fn describe(&self) -> String {
        let level = if self.scalar >= 0.999 {
            None
        } else if let Some(d) = self.db {
            Some(format!("{d:.0} dB"))
        } else {
            Some(format!("{:.0}%", self.scalar * 100.0))
        };
        match (level, self.muted) {
            (Some(l), true) => format!("{l}, muted"),
            (Some(l), false) => l,
            (None, true) => "muted".into(),
            (None, false) => "full".into(),
        }
    }
}

#[cfg(windows)]
pub use windows_impl::{check, set_full};

#[cfg(target_os = "macos")]
pub use mac_impl::{check, set_full};

/// Elsewhere there is nothing to check.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn check(_id: &str) -> Option<DeviceVolume> {
    None
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn set_full(_id: &str) -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
mod windows_impl {
    use std::ffi::c_void;

    use windows_sys::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::core::GUID;

    use super::DeviceVolume;

    const CLSID_MM_DEVICE_ENUMERATOR: GUID =
        GUID::from_u128(0xbcde0395_e52f_467c_8e3d_c4579291692e);
    const IID_IMM_DEVICE_ENUMERATOR: GUID =
        GUID::from_u128(0xa95664d2_9614_4f35_a746_de8db63617e6);
    const IID_IAUDIO_ENDPOINT_VOLUME: GUID =
        GUID::from_u128(0x5cdf2c82_841e_4546_9722_0cf74078229a);

    #[repr(C)]
    struct EnumeratorVtbl {
        _query_interface: usize,
        _add_ref: usize,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        _enum_audio_endpoints: usize,
        _get_default_audio_endpoint: usize,
        get_device: unsafe extern "system" fn(*mut c_void, *const u16, *mut *mut c_void) -> i32,
    }

    #[repr(C)]
    struct DeviceVtbl {
        _query_interface: usize,
        _add_ref: usize,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        activate: unsafe extern "system" fn(
            *mut c_void,
            *const GUID,
            u32,
            *const c_void,
            *mut *mut c_void,
        ) -> i32,
    }

    #[repr(C)]
    struct EndpointVolumeVtbl {
        _query_interface: usize,
        _add_ref: usize,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        _register_control_change_notify: usize,
        _unregister_control_change_notify: usize,
        get_channel_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
        _set_master_volume_level: usize,
        set_master_volume_level_scalar:
            unsafe extern "system" fn(*mut c_void, f32, *const GUID) -> i32,
        get_master_volume_level: unsafe extern "system" fn(*mut c_void, *mut f32) -> i32,
        get_master_volume_level_scalar: unsafe extern "system" fn(*mut c_void, *mut f32) -> i32,
        _set_channel_volume_level: usize,
        set_channel_volume_level_scalar:
            unsafe extern "system" fn(*mut c_void, u32, f32, *const GUID) -> i32,
        _get_channel_volume_level: usize,
        get_channel_volume_level_scalar:
            unsafe extern "system" fn(*mut c_void, u32, *mut f32) -> i32,
        set_mute: unsafe extern "system" fn(*mut c_void, i32, *const GUID) -> i32,
        get_mute: unsafe extern "system" fn(*mut c_void, *mut i32) -> i32,
    }

    /// A COM interface pointer, released when dropped.
    struct Com<V: 'static>(*mut c_void, std::marker::PhantomData<V>);

    impl<V> Com<V> {
        fn vtbl(&self) -> &V {
            // SAFETY: a COM object's first field is its method table, of this layout.
            unsafe { &**(self.0 as *const *const V) }
        }
    }

    impl<V> Drop for Com<V> {
        fn drop(&mut self) {
            // SAFETY: every COM table starts with QueryInterface, AddRef, Release.
            unsafe {
                let vt = *(self.0 as *const *const [usize; 3]);
                let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                    std::mem::transmute((*vt)[2]);
                release(self.0);
            }
        }
    }

    struct Apartment(bool);

    impl Drop for Apartment {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: balances the successful CoInitializeEx.
                unsafe { CoUninitialize() };
            }
        }
    }

    fn endpoint(id: &str) -> Option<(Apartment, Com<EndpointVolumeVtbl>)> {
        // SAFETY: a plain call; S_OK and S_FALSE are balanced by CoUninitialize.
        let apt = Apartment(unsafe {
            CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) >= 0
        });
        let mut p: *mut c_void = std::ptr::null_mut();
        // SAFETY: creating the device enumerator by its class and interface ids.
        let hr = unsafe {
            CoCreateInstance(
                &CLSID_MM_DEVICE_ENUMERATOR,
                std::ptr::null_mut(),
                CLSCTX_ALL,
                &IID_IMM_DEVICE_ENUMERATOR,
                &mut p,
            )
        };
        if hr < 0 || p.is_null() {
            return None;
        }
        let en = Com::<EnumeratorVtbl>(p, Default::default());
        let wide: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
        let mut d: *mut c_void = std::ptr::null_mut();
        // SAFETY: the id is NUL-terminated; the device comes back with a reference.
        let hr = unsafe { (en.vtbl().get_device)(en.0, wide.as_ptr(), &mut d) };
        if hr < 0 || d.is_null() {
            return None;
        }
        let dev = Com::<DeviceVtbl>(d, Default::default());
        let mut v: *mut c_void = std::ptr::null_mut();
        // SAFETY: activating the endpoint volume interface on the device.
        let hr = unsafe {
            (dev.vtbl().activate)(
                dev.0,
                &IID_IAUDIO_ENDPOINT_VOLUME,
                CLSCTX_ALL,
                std::ptr::null(),
                &mut v,
            )
        };
        if hr < 0 || v.is_null() {
            return None;
        }
        let _ = (en.vtbl().release, dev.vtbl().release);
        Some((apt, Com(v, Default::default())))
    }

    pub fn check(id: &str) -> Option<DeviceVolume> {
        let (_apt, ev) = endpoint(id)?;
        let vt = ev.vtbl();
        let (mut scalar, mut db, mut mute, mut n) = (1.0f32, 0.0f32, 0i32, 0u32);
        // SAFETY: plain getters into locals.
        unsafe {
            if (vt.get_master_volume_level_scalar)(ev.0, &mut scalar) < 0 {
                return None;
            }
            let have_db = (vt.get_master_volume_level)(ev.0, &mut db) >= 0;
            (vt.get_mute)(ev.0, &mut mute);
            (vt.get_channel_count)(ev.0, &mut n);
            let mut lowest = scalar;
            for c in 0..n.min(32) {
                let mut s = 1.0f32;
                if (vt.get_channel_volume_level_scalar)(ev.0, c, &mut s) >= 0 {
                    lowest = lowest.min(s);
                }
            }
            let _ = vt.release;
            Some(DeviceVolume {
                scalar: lowest,
                db: (have_db && lowest >= scalar).then_some(db),
                muted: mute != 0,
            })
        }
    }

    pub fn set_full(id: &str) -> Result<(), String> {
        let (_apt, ev) =
            endpoint(id).ok_or("Windows did not give this device's volume control")?;
        let vt = ev.vtbl();
        let mut n = 0u32;
        // SAFETY: plain setters; a null event context is allowed.
        unsafe {
            let hr = (vt.set_master_volume_level_scalar)(ev.0, 1.0, std::ptr::null());
            if hr < 0 {
                return Err(format!("Windows refused to change the volume ({hr:#x})"));
            }
            (vt.get_channel_count)(ev.0, &mut n);
            for c in 0..n.min(32) {
                (vt.set_channel_volume_level_scalar)(ev.0, c, 1.0, std::ptr::null());
            }
            (vt.set_mute)(ev.0, 0, std::ptr::null());
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod mac_impl {
    use std::ffi::c_void;

    use super::DeviceVolume;

    type ObjectId = u32;

    #[repr(C)]
    struct Address {
        selector: u32,
        scope: u32,
        element: u32,
    }

    const fn fourcc(s: &[u8; 4]) -> u32 {
        u32::from_be_bytes(*s)
    }
    const SYSTEM_OBJECT: ObjectId = 1;
    const TRANSLATE_UID: u32 = fourcc(b"uidd");
    const SCOPE_GLOBAL: u32 = fourcc(b"glob");
    const SCOPE_OUTPUT: u32 = fourcc(b"outp");
    const VOLUME_SCALAR: u32 = fourcc(b"volm");
    const VOLUME_DB: u32 = fourcc(b"vold");
    const MUTE: u32 = fourcc(b"mute");
    const UTF8: u32 = 0x0800_0100;

    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectHasProperty(id: ObjectId, a: *const Address) -> u8;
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

    fn device(uid: &str) -> Option<ObjectId> {
        // SAFETY: a CFString from UTF-8 bytes, released below.
        let s = unsafe {
            CFStringCreateWithBytes(std::ptr::null(), uid.as_ptr(), uid.len() as isize, UTF8, 0)
        };
        if s.is_null() {
            return None;
        }
        let a = Address {
            selector: TRANSLATE_UID,
            scope: SCOPE_GLOBAL,
            element: 0,
        };
        let (mut id, mut size) = (0 as ObjectId, std::mem::size_of::<ObjectId>() as u32);
        // SAFETY: the qualifier is a CFStringRef; the answer an AudioObjectID.
        let st = unsafe {
            AudioObjectGetPropertyData(
                SYSTEM_OBJECT,
                &a,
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

    fn get<T: Copy + Default>(dev: ObjectId, selector: u32, element: u32) -> Option<T> {
        let a = Address {
            selector,
            scope: SCOPE_OUTPUT,
            element,
        };
        // SAFETY: asks whether the property exists, then reads it into a local of its size.
        unsafe {
            if AudioObjectHasProperty(dev, &a) == 0 {
                return None;
            }
            let mut v = T::default();
            let mut size = std::mem::size_of::<T>() as u32;
            let st = AudioObjectGetPropertyData(
                dev,
                &a,
                0,
                std::ptr::null(),
                &mut size,
                &mut v as *mut T as *mut c_void,
            );
            (st == 0).then_some(v)
        }
    }

    fn set<T: Copy>(dev: ObjectId, selector: u32, element: u32, v: T) -> bool {
        let a = Address {
            selector,
            scope: SCOPE_OUTPUT,
            element,
        };
        // SAFETY: as `get`, writing a value of the property's size.
        unsafe {
            AudioObjectHasProperty(dev, &a) != 0
                && AudioObjectSetPropertyData(
                    dev,
                    &a,
                    0,
                    std::ptr::null(),
                    std::mem::size_of::<T>() as u32,
                    &v as *const T as *const c_void,
                ) == 0
        }
    }

    /// The main element (0) and the first channels, as far as they have a control.
    const ELEMENTS: std::ops::RangeInclusive<u32> = 0..=8;

    pub fn check(uid: &str) -> Option<DeviceVolume> {
        let dev = device(uid)?;
        let mut found: Option<(f32, Option<f32>)> = None;
        let mut muted = false;
        for e in ELEMENTS {
            if let Some(s) = get::<f32>(dev, VOLUME_SCALAR, e) {
                let db = get::<f32>(dev, VOLUME_DB, e);
                if found.is_none_or(|(low, _)| s < low) {
                    found = Some((s, db));
                }
            }
            if get::<u32>(dev, MUTE, e).is_some_and(|m| m != 0) {
                muted = true;
            }
        }
        match found {
            Some((scalar, db)) => Some(DeviceVolume { scalar, db, muted }),
            None if muted => Some(DeviceVolume {
                scalar: 1.0,
                db: None,
                muted,
            }),
            None => None,
        }
    }

    pub fn set_full(uid: &str) -> Result<(), String> {
        let dev = device(uid).ok_or("macOS did not find this device")?;
        let mut any = false;
        for e in ELEMENTS {
            any |= set::<f32>(dev, VOLUME_SCALAR, e, 1.0);
            any |= set::<u32>(dev, MUTE, e, 0);
        }
        if any {
            Ok(())
        } else {
            Err("macOS did not let BubbleWorks change this device's volume".into())
        }
    }
}

#[cfg(test)]
mod tests {
    /// Reads the default output's system volume: run by hand on a real machine
    /// (`cargo test -p bubble-engine device_volume -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn reads_default_output() {
        use cpal::traits::{DeviceTrait, HostTrait};
        let dev = cpal::default_host().default_output_device().expect("an output");
        let id = dev.id().expect("its id").id().to_string();
        println!("{id}: {:?}", super::check(&id));
    }
}
