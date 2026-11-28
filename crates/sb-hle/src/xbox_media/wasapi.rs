//! WASAPI (`MMDeviceEnumerator`, `IAudioClient`, `IAudioRenderClient`) et Windows Spatial Audio
//! (`ISpatialAudioClient`, `IAudioFormatEnumerator`, `ISpatialAudioObjectRenderStream`,
//! `ISpatialAudioObject`) en HLE pure Rust.
//!
//! Permet aux titres GDK / Series X utilisant WASAPI ou Windows Sonic / Spatial Audio
//! d'ouvrir le périphérique audio par défaut, de recevoir un cadencement événementiel fiable
//! (quantum 10 ms = 480 trames à 48 kHz) et, hors mode headless, de diffuser l'audio mixé
//! vers PipeWire via `Sdl3AudioStream`.

use core::ffi::c_void;
use core::mem::{offset_of, size_of};
use core::sync::atomic::{AtomicBool, Ordering, fence};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use parking_lot::Mutex;
use sb_common::abi::{E_INVALIDARG, E_NOINTERFACE, E_OUTOFMEMORY, E_POINTER, HResult, S_OK};
use sb_common::{ffi_guard, sb_debug, sb_info};
use sb_gpu::Sdl3AudioStream;

use crate::com::{ComHeader, Guid, IID_IUNKNOWN};
use crate::kernel_ext::com_ext::PropVariant;

const CHANNEL: &str = "wasapi";

/// Fréquence d'échantillonnage standard Xbox Series X / WASAPI (48 kHz).
const SAMPLE_RATE: u32 = 48_000;
/// Durée d'un quantum audio (10 ms = 480 trames à 48 kHz, soit 0x780 octets en f32 mono).
const QUANTUM_FRAMES: u32 = 480;
const QUANTUM_BYTES_MONO_F32: u32 = QUANTUM_FRAMES * 4;
const QUANTUM_HNS: i64 = 100_000; // 10 ms en unités de 100 ns.
const QUANTUM_DURATION: Duration = Duration::from_millis(10);

const DEVICE_STATE_ACTIVE: u32 = 0x0000_0001;
const E_DATA_FLOW_CAPTURE: u32 = 1;
const E_NOTFOUND: HResult = 0x8007_0490_u32 as i32;
const STG_E_ACCESSDENIED: HResult = 0x8003_0005_u32 as i32;

const VT_EMPTY: u16 = 0;
const VT_UI4: u16 = 19;
const VT_LPWSTR: u16 = 31;
const VT_BLOB: u16 = 65;

const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const SPEAKER_STEREO: u32 = 0x0000_0003; // FRONT_LEFT | FRONT_RIGHT

const AUDIO_OBJECT_FRONT_LEFT: u32 = 1 << 1;
const AUDIO_OBJECT_FRONT_RIGHT: u32 = 1 << 2;
const AUDIO_OBJECT_FRONT_CENTER: u32 = 1 << 3;
const AUDIO_OBJECT_LOW_FREQUENCY: u32 = 1 << 4;
const AUDIO_OBJECT_SIDE_LEFT: u32 = 1 << 5;
const AUDIO_OBJECT_SIDE_RIGHT: u32 = 1 << 6;
const AUDIO_OBJECT_BACK_LEFT: u32 = 1 << 7;
const AUDIO_OBJECT_BACK_RIGHT: u32 = 1 << 8;
const AUDIO_OBJECT_TOP_FRONT_LEFT: u32 = 1 << 9;
const AUDIO_OBJECT_TOP_FRONT_RIGHT: u32 = 1 << 10;
const AUDIO_OBJECT_TOP_BACK_LEFT: u32 = 1 << 11;
const AUDIO_OBJECT_TOP_BACK_RIGHT: u32 = 1 << 12;

/// `CLSID_MMDeviceEnumerator` `{BCDE0395-E52F-467C-8E3D-C4579291692E}`.
pub(crate) const CLSID_MMDEVICE_ENUMERATOR: Guid = Guid::new(
    0xBCDE_0395,
    0xE52F,
    0x467C,
    [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E],
);
/// `IID_IMMDeviceEnumerator` `{A95664D2-9614-4F35-A746-DE8DB63617E6}`.
pub(crate) const IID_IMMDEVICE_ENUMERATOR: Guid = Guid::new(
    0xA956_64D2,
    0x9614,
    0x4F35,
    [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6],
);
const IID_IMMDEVICE_COLLECTION: Guid = Guid::new(
    0x0BD7_A1BE,
    0x7A1A,
    0x44DB,
    [0x83, 0x97, 0xCC, 0x53, 0x92, 0x38, 0x7B, 0x5E],
);
const IID_IMMDEVICE: Guid = Guid::new(
    0xD666_063F,
    0x1587,
    0x4E43,
    [0x81, 0xF1, 0xB9, 0x48, 0xE8, 0x07, 0x36, 0x3F],
);
const IID_IPROPERTY_STORE: Guid = Guid::new(
    0x886D_8EEB,
    0x8CF2,
    0x4446,
    [0x8D, 0x02, 0xCD, 0xBA, 0x1D, 0xBD, 0xCF, 0x99],
);
const IID_IAUDIO_CLIENT: Guid = Guid::new(
    0x1CB9_AD4C,
    0xDBFA,
    0x4C32,
    [0xB1, 0x78, 0xC2, 0xF5, 0x68, 0xA7, 0x03, 0xB2],
);
const IID_IAUDIO_CLIENT2: Guid = Guid::new(
    0x7267_78CD,
    0xF60A,
    0x4EDA,
    [0x82, 0xDE, 0xE4, 0x76, 0x10, 0xCD, 0x78, 0xAA],
);
const IID_IAUDIO_CLIENT3: Guid = Guid::new(
    0x7ED4_EE07,
    0x8E67,
    0x4CD4,
    [0x8C, 0x1A, 0x2B, 0x7A, 0x59, 0x87, 0xAD, 0x42],
);
const IID_IAUDIO_RENDER_CLIENT: Guid = Guid::new(
    0xF294_ACFC,
    0x3146,
    0x4483,
    [0xA7, 0xBF, 0xAD, 0xDC, 0xA7, 0xC2, 0x60, 0xE2],
);
const IID_IAUDIO_CLOCK: Guid = Guid::new(
    0xCD63_314F,
    0x3FBA,
    0x4A1B,
    [0x81, 0x2C, 0xEF, 0x96, 0x35, 0x87, 0x28, 0xE7],
);
const IID_ISPATIAL_AUDIO_CLIENT: Guid = Guid::new(
    0xBBF8_E066,
    0xAAAA,
    0x49BE,
    [0x9A, 0x4D, 0xFD, 0x2A, 0x85, 0x8E, 0xA2, 0x7F],
);
const IID_IAUDIO_FORMAT_ENUMERATOR: Guid = Guid::new(
    0xDCDA_A858,
    0x895A,
    0x4A22,
    [0xA5, 0xEB, 0x67, 0xBD, 0xA5, 0x06, 0x09, 0x6D],
);
const IID_ISPATIAL_AUDIO_OBJECT_RENDER_STREAM_BASE: Guid = Guid::new(
    0xFEAA_F403,
    0xC1D8,
    0x450D,
    [0xAA, 0x05, 0xE0, 0xCC, 0xEE, 0x75, 0x02, 0xA8],
);
const IID_ISPATIAL_AUDIO_OBJECT_RENDER_STREAM: Guid = Guid::new(
    0xBAB5_F473,
    0xB423,
    0x477B,
    [0x85, 0xF5, 0xB5, 0xA3, 0x32, 0xA0, 0x41, 0x53],
);
const IID_ISPATIAL_AUDIO_OBJECT_BASE: Guid = Guid::new(
    0xCCE0_B8F2,
    0x8D4D,
    0x4EFB,
    [0xA8, 0xCF, 0x3D, 0x6E, 0xCF, 0x1C, 0x30, 0xE0],
);
const IID_ISPATIAL_AUDIO_OBJECT: Guid = Guid::new(
    0xDDE2_8967,
    0x521B,
    0x46E5,
    [0x8F, 0x00, 0xBD, 0x6F, 0x2B, 0xC8, 0xAB, 0x1D],
);
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: Guid = Guid::new(
    0x0000_0003,
    0x0000,
    0x0010,
    [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
);
const PKEY_AUDIO_ENDPOINT_FORM_FACTOR_FMTID: Guid = Guid::new(
    0x1DA5_D803,
    0xD492,
    0x4EDD,
    [0x8C, 0x23, 0xE0, 0xC0, 0xFF, 0xEE, 0x7F, 0x0E],
);
const PKEY_DEVICE_FRIENDLY_NAME_FMTID: Guid = Guid::new(
    0xA45C_254E,
    0xDF1C,
    0x4EFD,
    [0x80, 0x20, 0x67, 0xD1, 0x46, 0xA8, 0x50, 0xE0],
);

/// `PROPERTYKEY` Windows (`wtypes.h`, 20 octets).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PropertyKey {
    pub fmtid: Guid,
    pub pid: u32,
}

const _: () = {
    assert!(size_of::<PropertyKey>() == 20);
    assert!(offset_of!(PropertyKey, pid) == 16);
};

/// `WAVEFORMATEX` Windows (`mmreg.h`, 18 octets packés).
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct WaveFormatEx {
    pub format_tag: u16,
    pub channels: u16,
    pub samples_per_sec: u32,
    pub avg_bytes_per_sec: u32,
    pub block_align: u16,
    pub bits_per_sample: u16,
    pub cb_size: u16,
}

const _: () = assert!(size_of::<WaveFormatEx>() == 18);

/// `WAVEFORMATEXTENSIBLE` Windows (`mmreg.h`, 40 octets packés).
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct WaveFormatExtensible {
    pub format: WaveFormatEx,
    pub valid_bits_per_sample: u16,
    pub channel_mask: u32,
    pub sub_format: Guid,
}

const _: () = {
    assert!(size_of::<WaveFormatExtensible>() == 40);
    assert!(offset_of!(WaveFormatExtensible, valid_bits_per_sample) == 18);
    assert!(offset_of!(WaveFormatExtensible, channel_mask) == 20);
    assert!(offset_of!(WaveFormatExtensible, sub_format) == 24);
};

/// `SpatialAudioObjectRenderStreamActivationParams` (`spatialaudioclient.h`, 40 octets).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SpatialAudioActivationParams {
    pub object_format: *const WaveFormatEx,
    pub static_object_type_mask: u32,
    pub min_dynamic_object_count: u32,
    pub max_dynamic_object_count: u32,
    pub category: u32,
    pub event_handle: usize,
    pub notify_object: *mut c_void,
}

const _: () = {
    assert!(size_of::<SpatialAudioActivationParams>() == 40);
    assert!(offset_of!(SpatialAudioActivationParams, static_object_type_mask) == 8);
    assert!(offset_of!(SpatialAudioActivationParams, category) == 20);
    assert!(offset_of!(SpatialAudioActivationParams, event_handle) == 24);
    assert!(offset_of!(SpatialAudioActivationParams, notify_object) == 32);
};

/// Format statique 48 kHz mono float32 retourné par `IAudioFormatEnumerator::GetFormat`.
static MONO_48K_F32_FORMAT: WaveFormatEx = WaveFormatEx {
    format_tag: WAVE_FORMAT_IEEE_FLOAT,
    channels: 1,
    samples_per_sec: SAMPLE_RATE,
    avg_bytes_per_sec: SAMPLE_RATE * 4,
    block_align: 4,
    bits_per_sample: 32,
    cb_size: 0,
};

fn is_headless() -> bool {
    std::env::var("SB_HEADLESS")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

fn open_stereo_f32_output() -> Option<Sdl3AudioStream> {
    if is_headless() {
        return None;
    }
    Sdl3AudioStream::open_pcm(2, SAMPLE_RATE, true)
}

/// Alloue une chaîne UTF-16LE terminée par NUL via `libc::malloc` (compatible `CoTaskMemFree`).
fn alloc_cotask_utf16(s: &str) -> *mut u16 {
    let mut units: Vec<u16> = s.encode_utf16().collect();
    units.push(0);
    let byte_len = units.len() * size_of::<u16>();
    // SAFETY: allocation `malloc` libérable par l'invité via `CoTaskMemFree`.
    let raw = unsafe { libc::malloc(byte_len) }.cast::<u16>();
    if raw.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `raw` contient exactement `units.len()` éléments `u16` alloués.
    unsafe {
        core::ptr::copy_nonoverlapping(units.as_ptr(), raw, units.len());
    }
    raw
}

/// Alloue un `WAVEFORMATEXTENSIBLE` 48 kHz float32 via `libc::malloc` (compatible `CoTaskMemFree`).
fn alloc_cotask_mix_format() -> *mut WaveFormatExtensible {
    let fmt = WaveFormatExtensible {
        format: WaveFormatEx {
            format_tag: WAVE_FORMAT_EXTENSIBLE,
            channels: 2,
            samples_per_sec: SAMPLE_RATE,
            avg_bytes_per_sec: SAMPLE_RATE * 2 * 4,
            block_align: 2 * 4,
            bits_per_sample: 32,
            cb_size: 22,
        },
        valid_bits_per_sample: 32,
        channel_mask: SPEAKER_STEREO,
        sub_format: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    };
    // SAFETY: allocation `malloc` libérable par l'invité via `CoTaskMemFree`.
    let raw =
        unsafe { libc::malloc(size_of::<WaveFormatExtensible>()) }.cast::<WaveFormatExtensible>();
    if raw.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `raw` non-nul et de taille `size_of::<WaveFormatExtensible>()`.
    unsafe {
        core::ptr::write_unaligned(raw, fmt);
    }
    raw
}

/// Cadenceur événementiel WASAPI / Spatial Audio : signale `event_handle` toutes les 10 ms.
struct AudioPacer {
    running: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl AudioPacer {
    fn start(event_handle: usize) -> Self {
        let running = Arc::new(AtomicBool::new(true));
        if event_handle != 0 {
            // Réveil immédiat pour la première trame.
            let _ = crate::sync::SetEvent(event_handle);
        }
        let flag = Arc::clone(&running);
        let join = thread::Builder::new()
            .name("sb-wasapi-clock".into())
            .spawn(move || {
                while flag.load(Ordering::Acquire) {
                    thread::sleep(QUANTUM_DURATION);
                    if !flag.load(Ordering::Acquire) {
                        break;
                    }
                    if event_handle != 0 {
                        let _ = crate::sync::SetEvent(event_handle);
                    }
                }
            })
            .ok();
        Self { running, join }
    }

    fn stop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(handle) = self.join.take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioPacer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Point d'entrée appelé par `CoCreateInstance` pour instancier `CLSID_MMDeviceEnumerator`.
pub(crate) fn try_create_instance(
    clsid: &Guid,
    iid: &Guid,
    ppv: *mut *mut c_void,
) -> Option<HResult> {
    if *clsid != CLSID_MMDEVICE_ENUMERATOR {
        return None;
    }
    if *iid != IID_IMMDEVICE_ENUMERATOR && *iid != IID_IUNKNOWN {
        return Some(E_NOINTERFACE);
    }
    let obj = Box::new(MMDeviceEnumerator {
        header: ComHeader::new((&raw const MM_ENUM_VTBL).cast()),
    });
    // SAFETY: `ppv` validé non-nul par `CoCreateInstance`.
    unsafe {
        *ppv = Box::into_raw(obj).cast();
    }
    sb_info!(
        CHANNEL,
        "CoCreateInstance(CLSID_MMDeviceEnumerator) -> S_OK"
    );
    Some(S_OK)
}

// ============================================================================
// Macro d'aide IUnknown générique pour objets COM `Box`-alloués
// ============================================================================

macro_rules! impl_com_iunknown {
    ($ty:ty, $qi:ident, $addref:ident, $release:ident, [$($iid:expr),+ $(,)?]) => {
        extern "win64" fn $qi(
            this: *mut $ty,
            riid: *const Guid,
            ppv: *mut *mut c_void,
        ) -> HResult {
            ffi_guard!(CHANNEL, stringify!($qi), E_POINTER, {
                if ppv.is_null() {
                    return E_POINTER;
                }
                // SAFETY: `ppv` vérifié non-nul.
                unsafe { *ppv = core::ptr::null_mut() };
                if this.is_null() || riid.is_null() {
                    return E_INVALIDARG;
                }
                // SAFETY: `riid` non-nul.
                let g = unsafe { *riid };
                if g == IID_IUNKNOWN $(|| g == $iid)+ {
                    $addref(this);
                    // SAFETY: `ppv` vérifié non-nul.
                    unsafe { *ppv = this.cast() };
                    S_OK
                } else {
                    E_NOINTERFACE
                }
            })
        }

        extern "win64" fn $addref(this: *mut $ty) -> u32 {
            ffi_guard!(CHANNEL, stringify!($addref), 0, {
                if this.is_null() {
                    return 0;
                }
                // SAFETY: `this` pointe vers un objet COM valide alloué par `Box`.
                unsafe { (*this).header.ref_count.fetch_add(1, Ordering::Relaxed) + 1 }
            })
        }

        extern "win64" fn $release(this: *mut $ty) -> u32 {
            ffi_guard!(CHANNEL, stringify!($release), 0, {
                if this.is_null() {
                    return 0;
                }
                // SAFETY: `this` pointe vers un objet COM valide alloué par `Box`.
                let prev = unsafe { (*this).header.ref_count.fetch_sub(1, Ordering::AcqRel) };
                if prev == 1 {
                    fence(Ordering::Acquire);
                    // SAFETY: dernier compteur de référence tombé à 0.
                    drop(unsafe { Box::from_raw(this) });
                    0
                } else {
                    prev.saturating_sub(1)
                }
            })
        }
    };
}

// ============================================================================
// 1. IMMDeviceEnumerator
// ============================================================================

#[repr(C)]
struct MMDeviceEnumeratorVtbl {
    qi: extern "win64" fn(*mut MMDeviceEnumerator, *const Guid, *mut *mut c_void) -> HResult,
    add_ref: extern "win64" fn(*mut MMDeviceEnumerator) -> u32,
    release: extern "win64" fn(*mut MMDeviceEnumerator) -> u32,
    enum_audio_endpoints:
        extern "win64" fn(*mut MMDeviceEnumerator, u32, u32, *mut *mut c_void) -> HResult,
    get_default_audio_endpoint:
        extern "win64" fn(*mut MMDeviceEnumerator, u32, u32, *mut *mut c_void) -> HResult,
    get_device: extern "win64" fn(*mut MMDeviceEnumerator, *const u16, *mut *mut c_void) -> HResult,
    register_endpoint_notification_callback:
        extern "win64" fn(*mut MMDeviceEnumerator, *mut c_void) -> HResult,
    unregister_endpoint_notification_callback:
        extern "win64" fn(*mut MMDeviceEnumerator, *mut c_void) -> HResult,
}

#[repr(C)]
struct MMDeviceEnumerator {
    header: ComHeader,
}

impl_com_iunknown!(
    MMDeviceEnumerator,
    mm_enum_qi,
    mm_enum_add_ref,
    mm_enum_release,
    [IID_IMMDEVICE_ENUMERATOR]
);

static MM_ENUM_VTBL: MMDeviceEnumeratorVtbl = MMDeviceEnumeratorVtbl {
    qi: mm_enum_qi,
    add_ref: mm_enum_add_ref,
    release: mm_enum_release,
    enum_audio_endpoints: mm_enum_audio_endpoints,
    get_default_audio_endpoint: mm_enum_get_default_audio_endpoint,
    get_device: mm_enum_get_device,
    register_endpoint_notification_callback: mm_enum_register_cb,
    unregister_endpoint_notification_callback: mm_enum_unregister_cb,
};

extern "win64" fn mm_enum_audio_endpoints(
    _this: *mut MMDeviceEnumerator,
    data_flow: u32,
    state_mask: u32,
    pp_devices: *mut *mut c_void,
) -> HResult {
    ffi_guard!(
        CHANNEL,
        "IMMDeviceEnumerator::EnumAudioEndpoints",
        E_POINTER,
        {
            if pp_devices.is_null() {
                return E_POINTER;
            }
            let count =
                if data_flow != E_DATA_FLOW_CAPTURE && (state_mask & DEVICE_STATE_ACTIVE) != 0 {
                    1
                } else {
                    0
                };
            let col = Box::new(MMDeviceCollection {
                header: ComHeader::new((&raw const MM_COLL_VTBL).cast()),
                count,
            });
            // SAFETY: `pp_devices` vérifié non-nul.
            unsafe {
                *pp_devices = Box::into_raw(col).cast();
            }
            sb_debug!(
                CHANNEL,
                "EnumAudioEndpoints(flow={data_flow}, mask={state_mask:#x}) -> {count} périphérique(s)"
            );
            S_OK
        }
    )
}

extern "win64" fn mm_enum_get_default_audio_endpoint(
    _this: *mut MMDeviceEnumerator,
    data_flow: u32,
    role: u32,
    pp_endpoint: *mut *mut c_void,
) -> HResult {
    ffi_guard!(
        CHANNEL,
        "IMMDeviceEnumerator::GetDefaultAudioEndpoint",
        E_POINTER,
        {
            if pp_endpoint.is_null() {
                return E_POINTER;
            }
            if data_flow == E_DATA_FLOW_CAPTURE {
                // SAFETY: `pp_endpoint` vérifié non-nul.
                unsafe { *pp_endpoint = core::ptr::null_mut() };
                return E_NOTFOUND;
            }
            let dev = Box::new(MMDevice {
                header: ComHeader::new((&raw const MM_DEV_VTBL).cast()),
            });
            // SAFETY: `pp_endpoint` vérifié non-nul.
            unsafe {
                *pp_endpoint = Box::into_raw(dev).cast();
            }
            sb_debug!(
                CHANNEL,
                "GetDefaultAudioEndpoint(flow={data_flow}, role={role}) -> S_OK"
            );
            S_OK
        }
    )
}

extern "win64" fn mm_enum_get_device(
    _this: *mut MMDeviceEnumerator,
    _id: *const u16,
    pp_device: *mut *mut c_void,
) -> HResult {
    ffi_guard!(CHANNEL, "IMMDeviceEnumerator::GetDevice", E_POINTER, {
        if pp_device.is_null() {
            return E_POINTER;
        }
        let dev = Box::new(MMDevice {
            header: ComHeader::new((&raw const MM_DEV_VTBL).cast()),
        });
        // SAFETY: `pp_device` vérifié non-nul.
        unsafe {
            *pp_device = Box::into_raw(dev).cast();
        }
        S_OK
    })
}

extern "win64" fn mm_enum_register_cb(
    _this: *mut MMDeviceEnumerator,
    _client: *mut c_void,
) -> HResult {
    S_OK
}

extern "win64" fn mm_enum_unregister_cb(
    _this: *mut MMDeviceEnumerator,
    _client: *mut c_void,
) -> HResult {
    S_OK
}

// ============================================================================
// 2. IMMDeviceCollection
// ============================================================================

#[repr(C)]
struct MMDeviceCollectionVtbl {
    qi: extern "win64" fn(*mut MMDeviceCollection, *const Guid, *mut *mut c_void) -> HResult,
    add_ref: extern "win64" fn(*mut MMDeviceCollection) -> u32,
    release: extern "win64" fn(*mut MMDeviceCollection) -> u32,
    get_count: extern "win64" fn(*mut MMDeviceCollection, *mut u32) -> HResult,
    item: extern "win64" fn(*mut MMDeviceCollection, u32, *mut *mut c_void) -> HResult,
}

#[repr(C)]
struct MMDeviceCollection {
    header: ComHeader,
    count: u32,
}

impl_com_iunknown!(
    MMDeviceCollection,
    mm_coll_qi,
    mm_coll_add_ref,
    mm_coll_release,
    [IID_IMMDEVICE_COLLECTION]
);

static MM_COLL_VTBL: MMDeviceCollectionVtbl = MMDeviceCollectionVtbl {
    qi: mm_coll_qi,
    add_ref: mm_coll_add_ref,
    release: mm_coll_release,
    get_count: mm_coll_get_count,
    item: mm_coll_item,
};

extern "win64" fn mm_coll_get_count(this: *mut MMDeviceCollection, out: *mut u32) -> HResult {
    ffi_guard!(CHANNEL, "IMMDeviceCollection::GetCount", E_POINTER, {
        if this.is_null() || out.is_null() {
            return E_POINTER;
        }
        // SAFETY: `this` et `out` vérifiés non-nuls.
        unsafe {
            *out = (*this).count;
        }
        S_OK
    })
}

extern "win64" fn mm_coll_item(
    this: *mut MMDeviceCollection,
    index: u32,
    pp_device: *mut *mut c_void,
) -> HResult {
    ffi_guard!(CHANNEL, "IMMDeviceCollection::Item", E_POINTER, {
        if this.is_null() || pp_device.is_null() {
            return E_POINTER;
        }
        // SAFETY: `this` vérifié non-nul.
        let count = unsafe { (*this).count };
        if index >= count {
            // SAFETY: `pp_device` vérifié non-nul.
            unsafe { *pp_device = core::ptr::null_mut() };
            return E_INVALIDARG;
        }
        let dev = Box::new(MMDevice {
            header: ComHeader::new((&raw const MM_DEV_VTBL).cast()),
        });
        // SAFETY: `pp_device` vérifié non-nul.
        unsafe {
            *pp_device = Box::into_raw(dev).cast();
        }
        S_OK
    })
}

// ============================================================================
// 3. IMMDevice
// ============================================================================

#[repr(C)]
struct MMDeviceVtbl {
    qi: extern "win64" fn(*mut MMDevice, *const Guid, *mut *mut c_void) -> HResult,
    add_ref: extern "win64" fn(*mut MMDevice) -> u32,
    release: extern "win64" fn(*mut MMDevice) -> u32,
    activate: extern "win64" fn(
        *mut MMDevice,
        *const Guid,
        u32,
        *mut PropVariant,
        *mut *mut c_void,
    ) -> HResult,
    open_property_store: extern "win64" fn(*mut MMDevice, u32, *mut *mut c_void) -> HResult,
    get_id: extern "win64" fn(*mut MMDevice, *mut *mut u16) -> HResult,
    get_state: extern "win64" fn(*mut MMDevice, *mut u32) -> HResult,
}

#[repr(C)]
struct MMDevice {
    header: ComHeader,
}

impl_com_iunknown!(
    MMDevice,
    mm_dev_qi,
    mm_dev_add_ref,
    mm_dev_release,
    [IID_IMMDEVICE]
);

static MM_DEV_VTBL: MMDeviceVtbl = MMDeviceVtbl {
    qi: mm_dev_qi,
    add_ref: mm_dev_add_ref,
    release: mm_dev_release,
    activate: mm_dev_activate,
    open_property_store: mm_dev_open_property_store,
    get_id: mm_dev_get_id,
    get_state: mm_dev_get_state,
};

extern "win64" fn mm_dev_activate(
    _this: *mut MMDevice,
    iid: *const Guid,
    _clsctx: u32,
    _activation_params: *mut PropVariant,
    pp_interface: *mut *mut c_void,
) -> HResult {
    ffi_guard!(CHANNEL, "IMMDevice::Activate", E_POINTER, {
        if pp_interface.is_null() {
            return E_POINTER;
        }
        // SAFETY: `pp_interface` vérifié non-nul.
        unsafe { *pp_interface = core::ptr::null_mut() };
        if iid.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: `iid` vérifié non-nul.
        let g = unsafe { *iid };
        if g == IID_IAUDIO_CLIENT || g == IID_IAUDIO_CLIENT2 || g == IID_IAUDIO_CLIENT3 {
            let client = Box::new(AudioClient {
                header: ComHeader::new((&raw const AUDIO_CLIENT_VTBL).cast()),
                state: Mutex::new(AudioClientState {
                    event_handle: 0,
                    pacer: None,
                    channels: 2,
                    sample_rate: SAMPLE_RATE,
                    output: None,
                }),
            });
            // SAFETY: `pp_interface` vérifié non-nul.
            unsafe { *pp_interface = Box::into_raw(client).cast() };
            sb_info!(CHANNEL, "IMMDevice::Activate(IAudioClient) -> S_OK");
            S_OK
        } else if g == IID_ISPATIAL_AUDIO_CLIENT {
            let client = Box::new(SpatialAudioClient {
                header: ComHeader::new((&raw const SPATIAL_CLIENT_VTBL).cast()),
            });
            // SAFETY: `pp_interface` vérifié non-nul.
            unsafe { *pp_interface = Box::into_raw(client).cast() };
            sb_info!(CHANNEL, "IMMDevice::Activate(ISpatialAudioClient) -> S_OK");
            S_OK
        } else {
            sb_debug!(CHANNEL, "IMMDevice::Activate({g}) -> E_NOINTERFACE");
            E_NOINTERFACE
        }
    })
}

extern "win64" fn mm_dev_open_property_store(
    _this: *mut MMDevice,
    _access: u32,
    pp_props: *mut *mut c_void,
) -> HResult {
    ffi_guard!(CHANNEL, "IMMDevice::OpenPropertyStore", E_POINTER, {
        if pp_props.is_null() {
            return E_POINTER;
        }
        let ps = Box::new(PropertyStore {
            header: ComHeader::new((&raw const PROP_STORE_VTBL).cast()),
        });
        // SAFETY: `pp_props` vérifié non-nul.
        unsafe { *pp_props = Box::into_raw(ps).cast() };
        S_OK
    })
}

extern "win64" fn mm_dev_get_id(_this: *mut MMDevice, ppstr_id: *mut *mut u16) -> HResult {
    ffi_guard!(CHANNEL, "IMMDevice::GetId", E_POINTER, {
        if ppstr_id.is_null() {
            return E_POINTER;
        }
        let s = alloc_cotask_utf16("{0.0.0.00000000}.{scarletbridge-audio-default}");
        if s.is_null() {
            return E_OUTOFMEMORY;
        }
        // SAFETY: `ppstr_id` vérifié non-nul.
        unsafe { *ppstr_id = s };
        S_OK
    })
}

extern "win64" fn mm_dev_get_state(_this: *mut MMDevice, pdw_state: *mut u32) -> HResult {
    ffi_guard!(CHANNEL, "IMMDevice::GetState", E_POINTER, {
        if pdw_state.is_null() {
            return E_POINTER;
        }
        // SAFETY: `pdw_state` vérifié non-nul.
        unsafe { *pdw_state = DEVICE_STATE_ACTIVE };
        S_OK
    })
}

// ============================================================================
// 4. IPropertyStore
// ============================================================================

#[repr(C)]
struct PropertyStoreVtbl {
    qi: extern "win64" fn(*mut PropertyStore, *const Guid, *mut *mut c_void) -> HResult,
    add_ref: extern "win64" fn(*mut PropertyStore) -> u32,
    release: extern "win64" fn(*mut PropertyStore) -> u32,
    get_count: extern "win64" fn(*mut PropertyStore, *mut u32) -> HResult,
    get_at: extern "win64" fn(*mut PropertyStore, u32, *mut PropertyKey) -> HResult,
    get_value:
        extern "win64" fn(*mut PropertyStore, *const PropertyKey, *mut PropVariant) -> HResult,
    set_value:
        extern "win64" fn(*mut PropertyStore, *const PropertyKey, *const PropVariant) -> HResult,
    commit: extern "win64" fn(*mut PropertyStore) -> HResult,
}

#[repr(C)]
struct PropertyStore {
    header: ComHeader,
}

impl_com_iunknown!(
    PropertyStore,
    prop_store_qi,
    prop_store_add_ref,
    prop_store_release,
    [IID_IPROPERTY_STORE]
);

static PROP_STORE_VTBL: PropertyStoreVtbl = PropertyStoreVtbl {
    qi: prop_store_qi,
    add_ref: prop_store_add_ref,
    release: prop_store_release,
    get_count: prop_store_get_count,
    get_at: prop_store_get_at,
    get_value: prop_store_get_value,
    set_value: prop_store_set_value,
    commit: prop_store_commit,
};

extern "win64" fn prop_store_get_count(_this: *mut PropertyStore, out: *mut u32) -> HResult {
    ffi_guard!(CHANNEL, "IPropertyStore::GetCount", E_POINTER, {
        if out.is_null() {
            return E_POINTER;
        }
        // SAFETY: `out` vérifié non-nul.
        unsafe { *out = 2 };
        S_OK
    })
}

extern "win64" fn prop_store_get_at(
    _this: *mut PropertyStore,
    index: u32,
    out: *mut PropertyKey,
) -> HResult {
    ffi_guard!(CHANNEL, "IPropertyStore::GetAt", E_POINTER, {
        if out.is_null() {
            return E_POINTER;
        }
        let pk = match index {
            0 => PropertyKey {
                fmtid: PKEY_AUDIO_ENDPOINT_FORM_FACTOR_FMTID,
                pid: 0,
            },
            1 => PropertyKey {
                fmtid: PKEY_DEVICE_FRIENDLY_NAME_FMTID,
                pid: 14,
            },
            _ => return E_INVALIDARG,
        };
        // SAFETY: `out` vérifié non-nul.
        unsafe { *out = pk };
        S_OK
    })
}

extern "win64" fn prop_store_get_value(
    _this: *mut PropertyStore,
    key: *const PropertyKey,
    pv: *mut PropVariant,
) -> HResult {
    ffi_guard!(CHANNEL, "IPropertyStore::GetValue", E_POINTER, {
        if key.is_null() || pv.is_null() {
            return E_POINTER;
        }
        // SAFETY: `key` et `pv` vérifiés non-nuls.
        let (k, out) = unsafe { (*key, &mut *pv) };
        out.vt = VT_EMPTY;
        out.reserved = [0; 3];
        out.data = [0; 2];

        if k.fmtid == PKEY_AUDIO_ENDPOINT_FORM_FACTOR_FMTID && k.pid == 0 {
            // EndpointFormFactor::Speakers = 1.
            out.vt = VT_UI4;
            out.data[0] = 1;
        } else if k.fmtid == PKEY_DEVICE_FRIENDLY_NAME_FMTID && k.pid == 14 {
            let name = alloc_cotask_utf16("ScarletBridge Audio Output");
            if name.is_null() {
                return E_OUTOFMEMORY;
            }
            out.vt = VT_LPWSTR;
            out.data[0] = name as usize as u64;
        }
        S_OK
    })
}

extern "win64" fn prop_store_set_value(
    _this: *mut PropertyStore,
    _key: *const PropertyKey,
    _pv: *const PropVariant,
) -> HResult {
    STG_E_ACCESSDENIED
}

extern "win64" fn prop_store_commit(_this: *mut PropertyStore) -> HResult {
    S_OK
}

// ============================================================================
// 5. IAudioClient / IAudioRenderClient / IAudioClock
// ============================================================================

#[repr(C)]
struct AudioClientVtbl {
    qi: extern "win64" fn(*mut AudioClient, *const Guid, *mut *mut c_void) -> HResult,
    add_ref: extern "win64" fn(*mut AudioClient) -> u32,
    release: extern "win64" fn(*mut AudioClient) -> u32,
    initialize: extern "win64" fn(
        *mut AudioClient,
        u32,
        u32,
        i64,
        i64,
        *const WaveFormatEx,
        *const Guid,
    ) -> HResult,
    get_buffer_size: extern "win64" fn(*mut AudioClient, *mut u32) -> HResult,
    get_stream_latency: extern "win64" fn(*mut AudioClient, *mut i64) -> HResult,
    get_current_padding: extern "win64" fn(*mut AudioClient, *mut u32) -> HResult,
    is_format_supported: extern "win64" fn(
        *mut AudioClient,
        u32,
        *const WaveFormatEx,
        *mut *mut WaveFormatEx,
    ) -> HResult,
    get_mix_format: extern "win64" fn(*mut AudioClient, *mut *mut WaveFormatExtensible) -> HResult,
    get_device_period: extern "win64" fn(*mut AudioClient, *mut i64, *mut i64) -> HResult,
    start: extern "win64" fn(*mut AudioClient) -> HResult,
    stop: extern "win64" fn(*mut AudioClient) -> HResult,
    reset: extern "win64" fn(*mut AudioClient) -> HResult,
    set_event_handle: extern "win64" fn(*mut AudioClient, usize) -> HResult,
    get_service: extern "win64" fn(*mut AudioClient, *const Guid, *mut *mut c_void) -> HResult,
}

struct AudioClientState {
    event_handle: usize,
    pacer: Option<AudioPacer>,
    channels: u16,
    sample_rate: u32,
    output: Option<Arc<Mutex<Option<Sdl3AudioStream>>>>,
}

#[repr(C)]
struct AudioClient {
    header: ComHeader,
    state: Mutex<AudioClientState>,
}

impl_com_iunknown!(
    AudioClient,
    audio_client_qi,
    audio_client_add_ref,
    audio_client_release,
    [IID_IAUDIO_CLIENT, IID_IAUDIO_CLIENT2, IID_IAUDIO_CLIENT3]
);

static AUDIO_CLIENT_VTBL: AudioClientVtbl = AudioClientVtbl {
    qi: audio_client_qi,
    add_ref: audio_client_add_ref,
    release: audio_client_release,
    initialize: audio_client_initialize,
    get_buffer_size: audio_client_get_buffer_size,
    get_stream_latency: audio_client_get_stream_latency,
    get_current_padding: audio_client_get_current_padding,
    is_format_supported: audio_client_is_format_supported,
    get_mix_format: audio_client_get_mix_format,
    get_device_period: audio_client_get_device_period,
    start: audio_client_start,
    stop: audio_client_stop,
    reset: audio_client_reset,
    set_event_handle: audio_client_set_event_handle,
    get_service: audio_client_get_service,
};

extern "win64" fn audio_client_initialize(
    this: *mut AudioClient,
    _share_mode: u32,
    _stream_flags: u32,
    _buffer_duration: i64,
    _periodicity: i64,
    fmt: *const WaveFormatEx,
    _session_guid: *const Guid,
) -> HResult {
    ffi_guard!(CHANNEL, "IAudioClient::Initialize", E_POINTER, {
        if this.is_null() {
            return E_POINTER;
        }
        // SAFETY: `this` vérifié non-nul.
        let mut st = unsafe { (*this).state.lock() };
        let (channels, sample_rate, is_float) = if !fmt.is_null() {
            // SAFETY: `fmt` vérifié non-nul ; lecture non alignée pour struct packée.
            let wf = unsafe { core::ptr::read_unaligned(fmt) };
            let ch = wf.channels.max(1);
            let sr = wf.samples_per_sec.max(8_000);
            let flt = wf.format_tag == WAVE_FORMAT_IEEE_FLOAT || wf.bits_per_sample == 32;
            (ch, sr, flt)
        } else {
            (2, SAMPLE_RATE, true)
        };
        st.channels = channels;
        st.sample_rate = sample_rate;
        let stream = if is_headless() {
            None
        } else {
            Sdl3AudioStream::open_pcm(u32::from(channels), sample_rate, is_float)
        };
        st.output = Some(Arc::new(Mutex::new(stream)));
        S_OK
    })
}

extern "win64" fn audio_client_get_buffer_size(
    _this: *mut AudioClient,
    out_frames: *mut u32,
) -> HResult {
    ffi_guard!(CHANNEL, "IAudioClient::GetBufferSize", E_POINTER, {
        if out_frames.is_null() {
            return E_POINTER;
        }
        // SAFETY: `out_frames` vérifié non-nul.
        unsafe { *out_frames = QUANTUM_FRAMES * 2 };
        S_OK
    })
}

extern "win64" fn audio_client_get_stream_latency(
    _this: *mut AudioClient,
    out_latency: *mut i64,
) -> HResult {
    ffi_guard!(CHANNEL, "IAudioClient::GetStreamLatency", E_POINTER, {
        if out_latency.is_null() {
            return E_POINTER;
        }
        // SAFETY: `out_latency` vérifié non-nul.
        unsafe { *out_latency = QUANTUM_HNS };
        S_OK
    })
}

extern "win64" fn audio_client_get_current_padding(
    _this: *mut AudioClient,
    out_padding: *mut u32,
) -> HResult {
    ffi_guard!(CHANNEL, "IAudioClient::GetCurrentPadding", E_POINTER, {
        if out_padding.is_null() {
            return E_POINTER;
        }
        // SAFETY: `out_padding` vérifié non-nul.
        unsafe { *out_padding = 0 };
        S_OK
    })
}

extern "win64" fn audio_client_is_format_supported(
    _this: *mut AudioClient,
    _share_mode: u32,
    _fmt: *const WaveFormatEx,
    closest_match: *mut *mut WaveFormatEx,
) -> HResult {
    ffi_guard!(CHANNEL, "IAudioClient::IsFormatSupported", E_INVALIDARG, {
        if !closest_match.is_null() {
            // SAFETY: `closest_match` vérifié non-nul.
            unsafe { *closest_match = core::ptr::null_mut() };
        }
        S_OK
    })
}

extern "win64" fn audio_client_get_mix_format(
    _this: *mut AudioClient,
    pp_device_format: *mut *mut WaveFormatExtensible,
) -> HResult {
    ffi_guard!(CHANNEL, "IAudioClient::GetMixFormat", E_POINTER, {
        if pp_device_format.is_null() {
            return E_POINTER;
        }
        let fmt = alloc_cotask_mix_format();
        if fmt.is_null() {
            return E_OUTOFMEMORY;
        }
        // SAFETY: `pp_device_format` vérifié non-nul.
        unsafe { *pp_device_format = fmt };
        S_OK
    })
}

extern "win64" fn audio_client_get_device_period(
    _this: *mut AudioClient,
    default_period: *mut i64,
    minimum_period: *mut i64,
) -> HResult {
    ffi_guard!(CHANNEL, "IAudioClient::GetDevicePeriod", E_POINTER, {
        if !default_period.is_null() {
            // SAFETY: `default_period` vérifié non-nul.
            unsafe { *default_period = QUANTUM_HNS };
        }
        if !minimum_period.is_null() {
            // SAFETY: `minimum_period` vérifié non-nul.
            unsafe { *minimum_period = QUANTUM_HNS };
        }
        S_OK
    })
}

extern "win64" fn audio_client_start(this: *mut AudioClient) -> HResult {
    ffi_guard!(CHANNEL, "IAudioClient::Start", E_POINTER, {
        if this.is_null() {
            return E_POINTER;
        }
        // SAFETY: `this` vérifié non-nul.
        let mut st = unsafe { (*this).state.lock() };
        if st.pacer.is_none() && st.event_handle != 0 {
            st.pacer = Some(AudioPacer::start(st.event_handle));
        }
        S_OK
    })
}

extern "win64" fn audio_client_stop(this: *mut AudioClient) -> HResult {
    ffi_guard!(CHANNEL, "IAudioClient::Stop", E_POINTER, {
        if this.is_null() {
            return E_POINTER;
        }
        // SAFETY: `this` vérifié non-nul.
        let mut st = unsafe { (*this).state.lock() };
        st.pacer = None;
        S_OK
    })
}

extern "win64" fn audio_client_reset(_this: *mut AudioClient) -> HResult {
    S_OK
}

extern "win64" fn audio_client_set_event_handle(
    this: *mut AudioClient,
    event_handle: usize,
) -> HResult {
    ffi_guard!(CHANNEL, "IAudioClient::SetEventHandle", E_POINTER, {
        if this.is_null() {
            return E_POINTER;
        }
        // SAFETY: `this` vérifié non-nul.
        unsafe { (*this).state.lock().event_handle = event_handle };
        S_OK
    })
}

extern "win64" fn audio_client_get_service(
    this: *mut AudioClient,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> HResult {
    ffi_guard!(CHANNEL, "IAudioClient::GetService", E_POINTER, {
        if ppv.is_null() {
            return E_POINTER;
        }
        // SAFETY: `ppv` vérifié non-nul.
        unsafe { *ppv = core::ptr::null_mut() };
        if this.is_null() || riid.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: `riid` et `this` vérifiés non-nuls.
        let (g, st) = unsafe { (*riid, (*this).state.lock()) };
        if g == IID_IAUDIO_RENDER_CLIENT {
            let bytes_per_frame = usize::from(st.channels.max(1)) * 4;
            let rc = Box::new(AudioRenderClient {
                header: ComHeader::new((&raw const AUDIO_RENDER_CLIENT_VTBL).cast()),
                bytes_per_frame,
                scratch: Mutex::new(vec![0u8; QUANTUM_FRAMES as usize * 2 * bytes_per_frame]),
                output: st.output.clone(),
            });
            // SAFETY: `ppv` vérifié non-nul.
            unsafe { *ppv = Box::into_raw(rc).cast() };
            S_OK
        } else if g == IID_IAUDIO_CLOCK {
            let clk = Box::new(AudioClock {
                header: ComHeader::new((&raw const AUDIO_CLOCK_VTBL).cast()),
                freq: u64::from(st.sample_rate) * u64::from(st.channels) * 4,
            });
            // SAFETY: `ppv` vérifié non-nul.
            unsafe { *ppv = Box::into_raw(clk).cast() };
            S_OK
        } else {
            E_NOINTERFACE
        }
    })
}

#[repr(C)]
struct AudioRenderClientVtbl {
    qi: extern "win64" fn(*mut AudioRenderClient, *const Guid, *mut *mut c_void) -> HResult,
    add_ref: extern "win64" fn(*mut AudioRenderClient) -> u32,
    release: extern "win64" fn(*mut AudioRenderClient) -> u32,
    get_buffer: extern "win64" fn(*mut AudioRenderClient, u32, *mut *mut u8) -> HResult,
    release_buffer: extern "win64" fn(*mut AudioRenderClient, u32, u32) -> HResult,
}

#[repr(C)]
struct AudioRenderClient {
    header: ComHeader,
    bytes_per_frame: usize,
    scratch: Mutex<Vec<u8>>,
    output: Option<Arc<Mutex<Option<Sdl3AudioStream>>>>,
}

impl_com_iunknown!(
    AudioRenderClient,
    render_client_qi,
    render_client_add_ref,
    render_client_release,
    [IID_IAUDIO_RENDER_CLIENT]
);

static AUDIO_RENDER_CLIENT_VTBL: AudioRenderClientVtbl = AudioRenderClientVtbl {
    qi: render_client_qi,
    add_ref: render_client_add_ref,
    release: render_client_release,
    get_buffer: render_client_get_buffer,
    release_buffer: render_client_release_buffer,
};

extern "win64" fn render_client_get_buffer(
    this: *mut AudioRenderClient,
    num_frames: u32,
    pp_data: *mut *mut u8,
) -> HResult {
    ffi_guard!(CHANNEL, "IAudioRenderClient::GetBuffer", E_POINTER, {
        if this.is_null() || pp_data.is_null() {
            return E_POINTER;
        }
        // SAFETY: `this` vérifié non-nul.
        let rc = unsafe { &*this };
        let needed = (num_frames as usize).saturating_mul(rc.bytes_per_frame);
        let mut buf = rc.scratch.lock();
        if buf.len() < needed {
            buf.resize(needed, 0);
        }
        // SAFETY: `pp_data` vérifié non-nul.
        unsafe { *pp_data = buf.as_mut_ptr() };
        S_OK
    })
}

extern "win64" fn render_client_release_buffer(
    this: *mut AudioRenderClient,
    num_frames: u32,
    flags: u32,
) -> HResult {
    ffi_guard!(CHANNEL, "IAudioRenderClient::ReleaseBuffer", E_POINTER, {
        if this.is_null() {
            return E_POINTER;
        }
        // SAFETY: `this` vérifié non-nul.
        let rc = unsafe { &*this };
        let byte_count = (num_frames as usize).saturating_mul(rc.bytes_per_frame);
        let silent = (flags & 0x2) != 0; // AUDCLNT_BUFFERFLAGS_SILENT
        if !silent
            && byte_count > 0
            && let Some(ref out_arc) = rc.output
            && let Some(ref stream) = *out_arc.lock()
        {
            let buf = rc.scratch.lock();
            if byte_count <= buf.len() {
                stream.push_bytes(&buf[..byte_count]);
            }
        }
        S_OK
    })
}

#[repr(C)]
struct AudioClockVtbl {
    qi: extern "win64" fn(*mut AudioClock, *const Guid, *mut *mut c_void) -> HResult,
    add_ref: extern "win64" fn(*mut AudioClock) -> u32,
    release: extern "win64" fn(*mut AudioClock) -> u32,
    get_frequency: extern "win64" fn(*mut AudioClock, *mut u64) -> HResult,
    get_position: extern "win64" fn(*mut AudioClock, *mut u64, *mut u64) -> HResult,
    get_characteristics: extern "win64" fn(*mut AudioClock, *mut u32) -> HResult,
}

#[repr(C)]
struct AudioClock {
    header: ComHeader,
    freq: u64,
}

impl_com_iunknown!(
    AudioClock,
    audio_clock_qi,
    audio_clock_add_ref,
    audio_clock_release,
    [IID_IAUDIO_CLOCK]
);

static AUDIO_CLOCK_VTBL: AudioClockVtbl = AudioClockVtbl {
    qi: audio_clock_qi,
    add_ref: audio_clock_add_ref,
    release: audio_clock_release,
    get_frequency: audio_clock_get_frequency,
    get_position: audio_clock_get_position,
    get_characteristics: audio_clock_get_characteristics,
};

extern "win64" fn audio_clock_get_frequency(this: *mut AudioClock, out: *mut u64) -> HResult {
    ffi_guard!(CHANNEL, "IAudioClock::GetFrequency", E_POINTER, {
        if this.is_null() || out.is_null() {
            return E_POINTER;
        }
        // SAFETY: `this` et `out` vérifiés non-nuls.
        unsafe { *out = (*this).freq };
        S_OK
    })
}

extern "win64" fn audio_clock_get_position(
    _this: *mut AudioClock,
    pos: *mut u64,
    qpc: *mut u64,
) -> HResult {
    ffi_guard!(CHANNEL, "IAudioClock::GetPosition", E_POINTER, {
        if !pos.is_null() {
            // SAFETY: `pos` vérifié non-nul.
            unsafe { *pos = 0 };
        }
        if !qpc.is_null() {
            // SAFETY: `qpc` vérifié non-nul.
            unsafe { *qpc = 0 };
        }
        S_OK
    })
}

extern "win64" fn audio_clock_get_characteristics(
    _this: *mut AudioClock,
    out: *mut u32,
) -> HResult {
    ffi_guard!(CHANNEL, "IAudioClock::GetCharacteristics", E_POINTER, {
        if out.is_null() {
            return E_POINTER;
        }
        // SAFETY: `out` vérifié non-nul.
        unsafe { *out = 1 }; // AUDIOCLOCK_CHARACTERISTIC_FIXED_FREQ
        S_OK
    })
}

// ============================================================================
// 6. ISpatialAudioClient / IAudioFormatEnumerator
// ============================================================================

#[repr(C)]
struct SpatialAudioClientVtbl {
    qi: extern "win64" fn(*mut SpatialAudioClient, *const Guid, *mut *mut c_void) -> HResult,
    add_ref: extern "win64" fn(*mut SpatialAudioClient) -> u32,
    release: extern "win64" fn(*mut SpatialAudioClient) -> u32,
    get_static_object_position:
        extern "win64" fn(*mut SpatialAudioClient, u32, *mut f32, *mut f32, *mut f32) -> HResult,
    get_native_static_object_type_mask:
        extern "win64" fn(*mut SpatialAudioClient, *mut u32) -> HResult,
    get_max_dynamic_object_count: extern "win64" fn(*mut SpatialAudioClient, *mut u32) -> HResult,
    get_supported_audio_object_format_enumerator:
        extern "win64" fn(*mut SpatialAudioClient, *mut *mut c_void) -> HResult,
    get_max_frame_count:
        extern "win64" fn(*mut SpatialAudioClient, *const WaveFormatEx, *mut u32) -> HResult,
    is_audio_object_format_supported:
        extern "win64" fn(*mut SpatialAudioClient, *const WaveFormatEx) -> HResult,
    is_spatial_audio_stream_available:
        extern "win64" fn(*mut SpatialAudioClient, *const Guid, *const PropVariant) -> HResult,
    activate_spatial_audio_stream: extern "win64" fn(
        *mut SpatialAudioClient,
        *const PropVariant,
        *const Guid,
        *mut *mut c_void,
    ) -> HResult,
}

#[repr(C)]
struct SpatialAudioClient {
    header: ComHeader,
}

impl_com_iunknown!(
    SpatialAudioClient,
    spatial_client_qi,
    spatial_client_add_ref,
    spatial_client_release,
    [IID_ISPATIAL_AUDIO_CLIENT]
);

static SPATIAL_CLIENT_VTBL: SpatialAudioClientVtbl = SpatialAudioClientVtbl {
    qi: spatial_client_qi,
    add_ref: spatial_client_add_ref,
    release: spatial_client_release,
    get_static_object_position: spatial_get_static_position,
    get_native_static_object_type_mask: spatial_get_native_mask,
    get_max_dynamic_object_count: spatial_get_max_dynamic,
    get_supported_audio_object_format_enumerator: spatial_get_format_enum,
    get_max_frame_count: spatial_get_max_frame_count,
    is_audio_object_format_supported: spatial_is_format_supported,
    is_spatial_audio_stream_available: spatial_is_stream_available,
    activate_spatial_audio_stream: spatial_activate_stream,
};

extern "win64" fn spatial_get_static_position(
    _this: *mut SpatialAudioClient,
    obj_type: u32,
    px: *mut f32,
    py: *mut f32,
    pz: *mut f32,
) -> HResult {
    ffi_guard!(
        CHANNEL,
        "ISpatialAudioClient::GetStaticObjectPosition",
        E_POINTER,
        {
            if px.is_null() || py.is_null() || pz.is_null() {
                return E_POINTER;
            }
            let (x, y, z) = match obj_type {
                AUDIO_OBJECT_FRONT_LEFT => (-0.5_f32, 0.0_f32, -0.866_f32),
                AUDIO_OBJECT_FRONT_RIGHT => (0.5, 0.0, -0.866),
                AUDIO_OBJECT_FRONT_CENTER | AUDIO_OBJECT_LOW_FREQUENCY => (0.0, 0.0, -1.0),
                AUDIO_OBJECT_SIDE_LEFT => (-1.0, 0.0, 0.0),
                AUDIO_OBJECT_SIDE_RIGHT => (1.0, 0.0, 0.0),
                AUDIO_OBJECT_BACK_LEFT => (-0.707, 0.0, 0.707),
                AUDIO_OBJECT_BACK_RIGHT => (0.707, 0.0, 0.707),
                AUDIO_OBJECT_TOP_FRONT_LEFT => (-0.5, 0.707, -0.5),
                AUDIO_OBJECT_TOP_FRONT_RIGHT => (0.5, 0.707, -0.5),
                AUDIO_OBJECT_TOP_BACK_LEFT => (-0.5, 0.707, 0.5),
                AUDIO_OBJECT_TOP_BACK_RIGHT => (0.5, 0.707, 0.5),
                _ => (0.0, 0.0, -1.0),
            };
            // SAFETY: `px`, `py`, `pz` vérifiés non-nuls.
            unsafe {
                *px = x;
                *py = y;
                *pz = z;
            }
            S_OK
        }
    )
}

extern "win64" fn spatial_get_native_mask(
    _this: *mut SpatialAudioClient,
    out: *mut u32,
) -> HResult {
    ffi_guard!(
        CHANNEL,
        "ISpatialAudioClient::GetNativeStaticObjectTypeMask",
        E_POINTER,
        {
            if out.is_null() {
                return E_POINTER;
            }
            // SAFETY: `out` vérifié non-nul.
            unsafe { *out = AUDIO_OBJECT_FRONT_LEFT | AUDIO_OBJECT_FRONT_RIGHT };
            S_OK
        }
    )
}

extern "win64" fn spatial_get_max_dynamic(
    _this: *mut SpatialAudioClient,
    out: *mut u32,
) -> HResult {
    ffi_guard!(
        CHANNEL,
        "ISpatialAudioClient::GetMaxDynamicObjectCount",
        E_POINTER,
        {
            if out.is_null() {
                return E_POINTER;
            }
            // SAFETY: `out` vérifié non-nul.
            unsafe { *out = 128 };
            S_OK
        }
    )
}

extern "win64" fn spatial_get_format_enum(
    _this: *mut SpatialAudioClient,
    pp_enum: *mut *mut c_void,
) -> HResult {
    ffi_guard!(
        CHANNEL,
        "ISpatialAudioClient::GetSupportedAudioObjectFormatEnumerator",
        E_POINTER,
        {
            if pp_enum.is_null() {
                return E_POINTER;
            }
            let e = Box::new(AudioFormatEnumerator {
                header: ComHeader::new((&raw const FORMAT_ENUM_VTBL).cast()),
            });
            // SAFETY: `pp_enum` vérifié non-nul.
            unsafe { *pp_enum = Box::into_raw(e).cast() };
            S_OK
        }
    )
}

extern "win64" fn spatial_get_max_frame_count(
    _this: *mut SpatialAudioClient,
    _fmt: *const WaveFormatEx,
    out_frames: *mut u32,
) -> HResult {
    ffi_guard!(
        CHANNEL,
        "ISpatialAudioClient::GetMaxFrameCount",
        E_POINTER,
        {
            if out_frames.is_null() {
                return E_POINTER;
            }
            // SAFETY: `out_frames` vérifié non-nul.
            unsafe { *out_frames = QUANTUM_FRAMES };
            S_OK
        }
    )
}

extern "win64" fn spatial_is_format_supported(
    _this: *mut SpatialAudioClient,
    fmt: *const WaveFormatEx,
) -> HResult {
    ffi_guard!(
        CHANNEL,
        "ISpatialAudioClient::IsAudioObjectFormatSupported",
        E_POINTER,
        {
            if fmt.is_null() {
                return E_POINTER;
            }
            S_OK
        }
    )
}

extern "win64" fn spatial_is_stream_available(
    _this: *mut SpatialAudioClient,
    _stream_uuid: *const Guid,
    _aux: *const PropVariant,
) -> HResult {
    S_OK
}

extern "win64" fn spatial_activate_stream(
    _this: *mut SpatialAudioClient,
    activation_params: *const PropVariant,
    riid: *const Guid,
    pp_stream: *mut *mut c_void,
) -> HResult {
    ffi_guard!(
        CHANNEL,
        "ISpatialAudioClient::ActivateSpatialAudioStream",
        E_POINTER,
        {
            if pp_stream.is_null() {
                return E_POINTER;
            }
            // SAFETY: `pp_stream` vérifié non-nul.
            unsafe { *pp_stream = core::ptr::null_mut() };
            if riid.is_null() {
                return E_INVALIDARG;
            }
            // SAFETY: `riid` vérifié non-nul.
            let g = unsafe { *riid };
            if g != IID_ISPATIAL_AUDIO_OBJECT_RENDER_STREAM
                && g != IID_ISPATIAL_AUDIO_OBJECT_RENDER_STREAM_BASE
                && g != IID_IUNKNOWN
            {
                return E_NOINTERFACE;
            }
            let (event_handle, static_mask) = if !activation_params.is_null() {
                // SAFETY: `activation_params` vérifié non-nul.
                let pv = unsafe { &*activation_params };
                if pv.vt == VT_BLOB
                    && (pv.data[0] as usize) >= size_of::<SpatialAudioActivationParams>()
                    && pv.data[1] != 0
                {
                    // SAFETY: blob valide d'au moins 40 octets (`SpatialAudioActivationParams`).
                    let p =
                        unsafe { &*(pv.data[1] as usize as *const SpatialAudioActivationParams) };
                    (p.event_handle, p.static_object_type_mask)
                } else {
                    (0, AUDIO_OBJECT_FRONT_LEFT | AUDIO_OBJECT_FRONT_RIGHT)
                }
            } else {
                (0, AUDIO_OBJECT_FRONT_LEFT | AUDIO_OBJECT_FRONT_RIGHT)
            };

            let sdl_out = open_stereo_f32_output();
            sb_info!(
                CHANNEL,
                "ISpatialAudioClient::ActivateSpatialAudioStream(event={event_handle:#x}, mask={static_mask:#x}, pipewire={}) -> S_OK",
                sdl_out.is_some()
            );

            let stream = Box::new(SpatialAudioRenderStream {
                header: ComHeader::new((&raw const SPATIAL_STREAM_VTBL).cast()),
                state: Mutex::new(SpatialStreamState {
                    event_handle,
                    pacer: None,
                    channels: Vec::new(),
                    mix_buf: vec![0.0_f32; QUANTUM_FRAMES as usize * 2],
                    output: sdl_out,
                }),
            });
            // SAFETY: `pp_stream` vérifié non-nul.
            unsafe { *pp_stream = Box::into_raw(stream).cast() };
            S_OK
        }
    )
}

#[repr(C)]
struct AudioFormatEnumeratorVtbl {
    qi: extern "win64" fn(*mut AudioFormatEnumerator, *const Guid, *mut *mut c_void) -> HResult,
    add_ref: extern "win64" fn(*mut AudioFormatEnumerator) -> u32,
    release: extern "win64" fn(*mut AudioFormatEnumerator) -> u32,
    get_count: extern "win64" fn(*mut AudioFormatEnumerator, *mut u32) -> HResult,
    get_format:
        extern "win64" fn(*mut AudioFormatEnumerator, u32, *mut *const WaveFormatEx) -> HResult,
}

#[repr(C)]
struct AudioFormatEnumerator {
    header: ComHeader,
}

impl_com_iunknown!(
    AudioFormatEnumerator,
    format_enum_qi,
    format_enum_add_ref,
    format_enum_release,
    [IID_IAUDIO_FORMAT_ENUMERATOR]
);

static FORMAT_ENUM_VTBL: AudioFormatEnumeratorVtbl = AudioFormatEnumeratorVtbl {
    qi: format_enum_qi,
    add_ref: format_enum_add_ref,
    release: format_enum_release,
    get_count: format_enum_get_count,
    get_format: format_enum_get_format,
};

extern "win64" fn format_enum_get_count(
    _this: *mut AudioFormatEnumerator,
    out_count: *mut u32,
) -> HResult {
    ffi_guard!(CHANNEL, "IAudioFormatEnumerator::GetCount", E_POINTER, {
        if out_count.is_null() {
            return E_POINTER;
        }
        // SAFETY: `out_count` vérifié non-nul.
        unsafe { *out_count = 1 };
        S_OK
    })
}

extern "win64" fn format_enum_get_format(
    _this: *mut AudioFormatEnumerator,
    index: u32,
    out_fmt: *mut *const WaveFormatEx,
) -> HResult {
    ffi_guard!(CHANNEL, "IAudioFormatEnumerator::GetFormat", E_POINTER, {
        if out_fmt.is_null() {
            return E_POINTER;
        }
        if index != 0 {
            // SAFETY: `out_fmt` vérifié non-nul.
            unsafe { *out_fmt = core::ptr::null() };
            return E_INVALIDARG;
        }
        // SAFETY: `out_fmt` vérifié non-nul ; pointeur vers static valide pour toute la vie du processus.
        unsafe { *out_fmt = &raw const MONO_48K_F32_FORMAT };
        S_OK
    })
}

// ============================================================================
// 7. ISpatialAudioObjectRenderStream & ISpatialAudioObject
// ============================================================================

#[repr(C)]
struct SpatialAudioRenderStreamVtbl {
    qi: extern "win64" fn(*mut SpatialAudioRenderStream, *const Guid, *mut *mut c_void) -> HResult,
    add_ref: extern "win64" fn(*mut SpatialAudioRenderStream) -> u32,
    release: extern "win64" fn(*mut SpatialAudioRenderStream) -> u32,
    get_available_dynamic_object_count:
        extern "win64" fn(*mut SpatialAudioRenderStream, *mut u32) -> HResult,
    get_service:
        extern "win64" fn(*mut SpatialAudioRenderStream, *const Guid, *mut *mut c_void) -> HResult,
    start: extern "win64" fn(*mut SpatialAudioRenderStream) -> HResult,
    stop: extern "win64" fn(*mut SpatialAudioRenderStream) -> HResult,
    reset: extern "win64" fn(*mut SpatialAudioRenderStream) -> HResult,
    begin_updating_audio_objects:
        extern "win64" fn(*mut SpatialAudioRenderStream, *mut u32, *mut u32) -> HResult,
    end_updating_audio_objects: extern "win64" fn(*mut SpatialAudioRenderStream) -> HResult,
    activate_spatial_audio_object:
        extern "win64" fn(*mut SpatialAudioRenderStream, u32, *mut *mut c_void) -> HResult,
}

struct SpatialChannelSlot {
    object_type: u32,
    pcm: Arc<Mutex<Vec<f32>>>,
}

struct SpatialStreamState {
    event_handle: usize,
    pacer: Option<AudioPacer>,
    channels: Vec<SpatialChannelSlot>,
    mix_buf: Vec<f32>,
    output: Option<Sdl3AudioStream>,
}

#[repr(C)]
struct SpatialAudioRenderStream {
    header: ComHeader,
    state: Mutex<SpatialStreamState>,
}

impl_com_iunknown!(
    SpatialAudioRenderStream,
    spatial_stream_qi,
    spatial_stream_add_ref,
    spatial_stream_release,
    [
        IID_ISPATIAL_AUDIO_OBJECT_RENDER_STREAM,
        IID_ISPATIAL_AUDIO_OBJECT_RENDER_STREAM_BASE,
    ]
);

static SPATIAL_STREAM_VTBL: SpatialAudioRenderStreamVtbl = SpatialAudioRenderStreamVtbl {
    qi: spatial_stream_qi,
    add_ref: spatial_stream_add_ref,
    release: spatial_stream_release,
    get_available_dynamic_object_count: spatial_stream_avail_dynamic,
    get_service: spatial_stream_get_service,
    start: spatial_stream_start,
    stop: spatial_stream_stop,
    reset: spatial_stream_reset,
    begin_updating_audio_objects: spatial_stream_begin_update,
    end_updating_audio_objects: spatial_stream_end_update,
    activate_spatial_audio_object: spatial_stream_activate_object,
};

extern "win64" fn spatial_stream_avail_dynamic(
    _this: *mut SpatialAudioRenderStream,
    out: *mut u32,
) -> HResult {
    ffi_guard!(
        CHANNEL,
        "ISpatialAudioObjectRenderStream::GetAvailableDynamicObjectCount",
        E_POINTER,
        {
            if out.is_null() {
                return E_POINTER;
            }
            // SAFETY: `out` vérifié non-nul.
            unsafe { *out = 0 };
            S_OK
        }
    )
}

extern "win64" fn spatial_stream_get_service(
    _this: *mut SpatialAudioRenderStream,
    _riid: *const Guid,
    ppv: *mut *mut c_void,
) -> HResult {
    ffi_guard!(
        CHANNEL,
        "ISpatialAudioObjectRenderStream::GetService",
        E_POINTER,
        {
            if !ppv.is_null() {
                // SAFETY: `ppv` vérifié non-nul.
                unsafe { *ppv = core::ptr::null_mut() };
            }
            E_NOINTERFACE
        }
    )
}

extern "win64" fn spatial_stream_start(this: *mut SpatialAudioRenderStream) -> HResult {
    ffi_guard!(
        CHANNEL,
        "ISpatialAudioObjectRenderStream::Start",
        E_POINTER,
        {
            if this.is_null() {
                return E_POINTER;
            }
            // SAFETY: `this` vérifié non-nul.
            let mut st = unsafe { (*this).state.lock() };
            if st.pacer.is_none() {
                let ev = st.event_handle;
                st.pacer = Some(AudioPacer::start(ev));
                sb_info!(
                    CHANNEL,
                    "ISpatialAudioObjectRenderStream::Start(event={ev:#x}, quantum={QUANTUM_FRAMES}@48kHz)"
                );
            }
            S_OK
        }
    )
}

extern "win64" fn spatial_stream_stop(this: *mut SpatialAudioRenderStream) -> HResult {
    ffi_guard!(
        CHANNEL,
        "ISpatialAudioObjectRenderStream::Stop",
        E_POINTER,
        {
            if this.is_null() {
                return E_POINTER;
            }
            // SAFETY: `this` vérifié non-nul.
            let mut st = unsafe { (*this).state.lock() };
            st.pacer = None;
            S_OK
        }
    )
}

extern "win64" fn spatial_stream_reset(_this: *mut SpatialAudioRenderStream) -> HResult {
    S_OK
}

extern "win64" fn spatial_stream_begin_update(
    _this: *mut SpatialAudioRenderStream,
    avail_dynamic: *mut u32,
    frame_count: *mut u32,
) -> HResult {
    ffi_guard!(
        CHANNEL,
        "ISpatialAudioObjectRenderStream::BeginUpdatingAudioObjects",
        E_POINTER,
        {
            if !avail_dynamic.is_null() {
                // SAFETY: `avail_dynamic` vérifié non-nul.
                unsafe { *avail_dynamic = 0 };
            }
            if !frame_count.is_null() {
                // SAFETY: `frame_count` vérifié non-nul.
                unsafe { *frame_count = QUANTUM_FRAMES };
            }
            S_OK
        }
    )
}

extern "win64" fn spatial_stream_end_update(this: *mut SpatialAudioRenderStream) -> HResult {
    ffi_guard!(
        CHANNEL,
        "ISpatialAudioObjectRenderStream::EndUpdatingAudioObjects",
        E_POINTER,
        {
            if this.is_null() {
                return E_POINTER;
            }
            // SAFETY: `this` vérifié non-nul.
            let mut st = unsafe { (*this).state.lock() };
            if st.output.is_none() || st.channels.is_empty() {
                return S_OK;
            }
            let frames = QUANTUM_FRAMES as usize;
            let SpatialStreamState {
                channels,
                mix_buf,
                output,
                ..
            } = &mut *st;
            mix_buf.fill(0.0);
            for slot in channels.iter() {
                let (gl, gr) = match slot.object_type {
                    AUDIO_OBJECT_FRONT_LEFT
                    | AUDIO_OBJECT_SIDE_LEFT
                    | AUDIO_OBJECT_BACK_LEFT
                    | AUDIO_OBJECT_TOP_FRONT_LEFT
                    | AUDIO_OBJECT_TOP_BACK_LEFT => (1.0_f32, 0.0_f32),
                    AUDIO_OBJECT_FRONT_RIGHT
                    | AUDIO_OBJECT_SIDE_RIGHT
                    | AUDIO_OBJECT_BACK_RIGHT
                    | AUDIO_OBJECT_TOP_FRONT_RIGHT
                    | AUDIO_OBJECT_TOP_BACK_RIGHT => (0.0, 1.0),
                    _ => (0.707_f32, 0.707_f32),
                };
                let mut pcm = slot.pcm.lock();
                let n = frames.min(pcm.len());
                for i in 0..n {
                    let s = pcm[i];
                    mix_buf[i * 2] += s * gl;
                    mix_buf[i * 2 + 1] += s * gr;
                }
                pcm.fill(0.0);
            }
            if let Some(ref stream) = *output {
                // SAFETY: réinterprétation `f32` -> `[u8]` sur slice contiguë valide.
                let bytes = unsafe {
                    core::slice::from_raw_parts(
                        mix_buf.as_ptr().cast::<u8>(),
                        mix_buf.len() * size_of::<f32>(),
                    )
                };
                stream.push_bytes(bytes);
            }
            S_OK
        }
    )
}

extern "win64" fn spatial_stream_activate_object(
    this: *mut SpatialAudioRenderStream,
    object_type: u32,
    pp_object: *mut *mut c_void,
) -> HResult {
    ffi_guard!(
        CHANNEL,
        "ISpatialAudioObjectRenderStream::ActivateSpatialAudioObject",
        E_POINTER,
        {
            if this.is_null() || pp_object.is_null() {
                return E_POINTER;
            }
            let pcm = Arc::new(Mutex::new(vec![0.0_f32; QUANTUM_FRAMES as usize]));
            // SAFETY: `this` vérifié non-nul.
            unsafe {
                (*this).state.lock().channels.push(SpatialChannelSlot {
                    object_type,
                    pcm: Arc::clone(&pcm),
                });
            }
            let obj = Box::new(SpatialAudioObject {
                header: ComHeader::new((&raw const SPATIAL_OBJ_VTBL).cast()),
                object_type,
                pcm,
            });
            // SAFETY: `pp_object` vérifié non-nul.
            unsafe { *pp_object = Box::into_raw(obj).cast() };
            S_OK
        }
    )
}

#[repr(C)]
struct SpatialAudioObjectVtbl {
    qi: extern "win64" fn(*mut SpatialAudioObject, *const Guid, *mut *mut c_void) -> HResult,
    add_ref: extern "win64" fn(*mut SpatialAudioObject) -> u32,
    release: extern "win64" fn(*mut SpatialAudioObject) -> u32,
    get_buffer: extern "win64" fn(*mut SpatialAudioObject, *mut *mut u8, *mut u32) -> HResult,
    set_end_of_stream: extern "win64" fn(*mut SpatialAudioObject, u32) -> HResult,
    is_active: extern "win64" fn(*mut SpatialAudioObject, *mut i32) -> HResult,
    get_audio_object_type: extern "win64" fn(*mut SpatialAudioObject, *mut u32) -> HResult,
    set_position: extern "win64" fn(*mut SpatialAudioObject, f32, f32, f32) -> HResult,
    set_volume: extern "win64" fn(*mut SpatialAudioObject, f32) -> HResult,
}

#[repr(C)]
struct SpatialAudioObject {
    header: ComHeader,
    object_type: u32,
    pcm: Arc<Mutex<Vec<f32>>>,
}

impl_com_iunknown!(
    SpatialAudioObject,
    spatial_obj_qi,
    spatial_obj_add_ref,
    spatial_obj_release,
    [IID_ISPATIAL_AUDIO_OBJECT, IID_ISPATIAL_AUDIO_OBJECT_BASE]
);

static SPATIAL_OBJ_VTBL: SpatialAudioObjectVtbl = SpatialAudioObjectVtbl {
    qi: spatial_obj_qi,
    add_ref: spatial_obj_add_ref,
    release: spatial_obj_release,
    get_buffer: spatial_obj_get_buffer,
    set_end_of_stream: spatial_obj_set_eos,
    is_active: spatial_obj_is_active,
    get_audio_object_type: spatial_obj_get_type,
    set_position: spatial_obj_set_pos,
    set_volume: spatial_obj_set_vol,
};

extern "win64" fn spatial_obj_get_buffer(
    this: *mut SpatialAudioObject,
    pp_buf: *mut *mut u8,
    p_len: *mut u32,
) -> HResult {
    ffi_guard!(CHANNEL, "ISpatialAudioObject::GetBuffer", E_POINTER, {
        if this.is_null() || pp_buf.is_null() || p_len.is_null() {
            return E_POINTER;
        }
        // SAFETY: `this` vérifié non-nul.
        let mut pcm = unsafe { (*this).pcm.lock() };
        if pcm.len() < QUANTUM_FRAMES as usize {
            pcm.resize(QUANTUM_FRAMES as usize, 0.0);
        }
        // SAFETY: `pp_buf` et `p_len` vérifiés non-nuls ; buffer stable tant que l'objet vit.
        unsafe {
            *pp_buf = pcm.as_mut_ptr().cast::<u8>();
            *p_len = QUANTUM_BYTES_MONO_F32;
        }
        S_OK
    })
}

extern "win64" fn spatial_obj_set_eos(_this: *mut SpatialAudioObject, _frames: u32) -> HResult {
    S_OK
}

extern "win64" fn spatial_obj_is_active(
    _this: *mut SpatialAudioObject,
    out_active: *mut i32,
) -> HResult {
    ffi_guard!(CHANNEL, "ISpatialAudioObject::IsActive", E_POINTER, {
        if out_active.is_null() {
            return E_POINTER;
        }
        // SAFETY: `out_active` vérifié non-nul.
        unsafe { *out_active = 1 };
        S_OK
    })
}

extern "win64" fn spatial_obj_get_type(
    this: *mut SpatialAudioObject,
    out_type: *mut u32,
) -> HResult {
    ffi_guard!(
        CHANNEL,
        "ISpatialAudioObject::GetAudioObjectType",
        E_POINTER,
        {
            if this.is_null() || out_type.is_null() {
                return E_POINTER;
            }
            // SAFETY: `this` et `out_type` vérifiés non-nuls.
            unsafe { *out_type = (*this).object_type };
            S_OK
        }
    )
}

extern "win64" fn spatial_obj_set_pos(
    _this: *mut SpatialAudioObject,
    _x: f32,
    _y: f32,
    _z: f32,
) -> HResult {
    S_OK
}

extern "win64" fn spatial_obj_set_vol(_this: *mut SpatialAudioObject, _vol: f32) -> HResult {
    S_OK
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::{CreateEventW, WaitForSingleObject, close_waitable_handle};

    #[test]
    fn wasapi_spatial_audio_full_lifecycle_signals_event() {
        let mut p_enum: *mut c_void = core::ptr::null_mut();
        assert_eq!(
            try_create_instance(
                &CLSID_MMDEVICE_ENUMERATOR,
                &IID_IMMDEVICE_ENUMERATOR,
                &mut p_enum
            ),
            Some(S_OK)
        );
        assert!(!p_enum.is_null());

        // EnumAudioEndpoints + GetDefaultAudioEndpoint.
        let e = p_enum.cast::<MMDeviceEnumerator>();
        let mut p_coll: *mut c_void = core::ptr::null_mut();
        assert_eq!(
            mm_enum_audio_endpoints(e, 0, DEVICE_STATE_ACTIVE, &mut p_coll),
            S_OK
        );
        let coll = p_coll.cast::<MMDeviceCollection>();
        let mut count = 0u32;
        assert_eq!(mm_coll_get_count(coll, &mut count), S_OK);
        assert_eq!(count, 1);
        mm_coll_release(coll);

        let mut p_dev: *mut c_void = core::ptr::null_mut();
        assert_eq!(
            mm_enum_get_default_audio_endpoint(e, 0, 0, &mut p_dev),
            S_OK
        );
        let dev = p_dev.cast::<MMDevice>();

        // GetId -> CoTaskMemFree-compatible.
        let mut id_ptr: *mut u16 = core::ptr::null_mut();
        assert_eq!(mm_dev_get_id(dev, &mut id_ptr), S_OK);
        assert!(!id_ptr.is_null());
        // SAFETY: libération via `libc::free` (identique à `CoTaskMemFree`).
        unsafe { libc::free(id_ptr.cast()) };

        // Activate IAudioClient + GetMixFormat -> 2ch 48kHz float32.
        let mut p_ac: *mut c_void = core::ptr::null_mut();
        assert_eq!(
            mm_dev_activate(dev, &IID_IAUDIO_CLIENT, 1, core::ptr::null_mut(), &mut p_ac),
            S_OK
        );
        let ac = p_ac.cast::<AudioClient>();
        let mut mix_ptr: *mut WaveFormatExtensible = core::ptr::null_mut();
        assert_eq!(audio_client_get_mix_format(ac, &mut mix_ptr), S_OK);
        assert!(!mix_ptr.is_null());
        // SAFETY: `mix_ptr` alloué par `GetMixFormat`.
        let mix = unsafe { core::ptr::read_unaligned(mix_ptr) };
        let ch = mix.format.channels;
        let sr = mix.format.samples_per_sec;
        assert_eq!(ch, 2);
        assert_eq!(sr, SAMPLE_RATE);
        // SAFETY: libération via `libc::free` (identique à `CoTaskMemFree`).
        unsafe { libc::free(mix_ptr.cast()) };
        audio_client_release(ac);

        // Activate ISpatialAudioClient -> GetSupportedAudioObjectFormatEnumerator -> ActivateSpatialAudioStream.
        let mut p_sac: *mut c_void = core::ptr::null_mut();
        assert_eq!(
            mm_dev_activate(
                dev,
                &IID_ISPATIAL_AUDIO_CLIENT,
                1,
                core::ptr::null_mut(),
                &mut p_sac
            ),
            S_OK
        );
        let sac = p_sac.cast::<SpatialAudioClient>();
        let mut p_fmt_enum: *mut c_void = core::ptr::null_mut();
        assert_eq!(spatial_get_format_enum(sac, &mut p_fmt_enum), S_OK);
        let fmt_enum = p_fmt_enum.cast::<AudioFormatEnumerator>();
        let mut fmt_cnt = 0u32;
        assert_eq!(format_enum_get_count(fmt_enum, &mut fmt_cnt), S_OK);
        assert_eq!(fmt_cnt, 1);
        let mut fmt_ptr: *const WaveFormatEx = core::ptr::null();
        assert_eq!(format_enum_get_format(fmt_enum, 0, &mut fmt_ptr), S_OK);
        assert_eq!(spatial_is_format_supported(sac, fmt_ptr), S_OK);

        let ev = CreateEventW(core::ptr::null_mut(), 0, 0, core::ptr::null());
        assert_ne!(ev, 0);
        let params = SpatialAudioActivationParams {
            object_format: fmt_ptr,
            static_object_type_mask: AUDIO_OBJECT_FRONT_LEFT | AUDIO_OBJECT_FRONT_RIGHT,
            min_dynamic_object_count: 0,
            max_dynamic_object_count: 0,
            category: 6,
            event_handle: ev,
            notify_object: core::ptr::null_mut(),
        };
        let pv = PropVariant {
            vt: VT_BLOB,
            reserved: [0; 3],
            data: [
                size_of::<SpatialAudioActivationParams>() as u64,
                (&raw const params) as usize as u64,
            ],
        };
        let mut p_stream: *mut c_void = core::ptr::null_mut();
        assert_eq!(
            spatial_activate_stream(
                sac,
                &pv,
                &IID_ISPATIAL_AUDIO_OBJECT_RENDER_STREAM,
                &mut p_stream
            ),
            S_OK
        );
        let stream = p_stream.cast::<SpatialAudioRenderStream>();
        assert_eq!(spatial_stream_start(stream), S_OK);

        // L'événement doit être signalé par le cadenceur audio.
        assert_eq!(WaitForSingleObject(ev, 500), 0);

        let mut avail = 99u32;
        let mut frames = 0u32;
        assert_eq!(
            spatial_stream_begin_update(stream, &mut avail, &mut frames),
            S_OK
        );
        assert_eq!(frames, QUANTUM_FRAMES);

        let mut p_obj: *mut c_void = core::ptr::null_mut();
        assert_eq!(
            spatial_stream_activate_object(stream, AUDIO_OBJECT_FRONT_LEFT, &mut p_obj),
            S_OK
        );
        let obj = p_obj.cast::<SpatialAudioObject>();
        let mut buf: *mut u8 = core::ptr::null_mut();
        let mut buf_len = 0u32;
        assert_eq!(spatial_obj_get_buffer(obj, &mut buf, &mut buf_len), S_OK);
        assert!(!buf.is_null());
        assert_eq!(buf_len, QUANTUM_BYTES_MONO_F32);
        assert_eq!(spatial_stream_end_update(stream), S_OK);

        assert_eq!(spatial_stream_stop(stream), S_OK);
        spatial_obj_release(obj);
        spatial_stream_release(stream);
        format_enum_release(fmt_enum);
        spatial_client_release(sac);
        mm_dev_release(dev);
        mm_enum_release(e);
        close_waitable_handle(ev);
    }
}
