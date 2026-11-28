//! Liaison dynamique sûre vers `libSDL3.so.0` (fenêtre Vulkan Wayland/Hyprland,
//! flux audio PipeWire et manettes Xbox avec vibrations).

use core::ffi::{c_char, c_int, c_void};
use std::ffi::{CStr, CString};
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use sb_common::{sb_debug, sb_info, sb_warn};

pub const SDL_INIT_AUDIO: u32 = 0x0000_0010;
pub const SDL_INIT_VIDEO: u32 = 0x0000_0020;
pub const SDL_INIT_GAMEPAD: u32 = 0x0000_2000;

pub const SDL_WINDOW_RESIZABLE: u64 = 0x0000_0000_0000_0020;
pub const SDL_WINDOW_VULKAN: u64 = 0x0000_0000_1000_0000;

pub const SDL_EVENT_QUIT: u32 = 0x100;
pub const SDL_EVENT_WINDOW_CLOSE_REQUESTED: u32 = 0x203;
pub const SDL_EVENT_KEY_DOWN: u32 = 0x300;
pub const SDL_EVENT_KEY_UP: u32 = 0x301;

pub const SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK: u32 = 0xFFFF_FFFF;
pub const SDL_AUDIO_S16LE: u32 = 0x8010;
pub const SDL_AUDIO_F32LE: u32 = 0x8120;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SdlAudioSpec {
    pub format: u32,
    pub channels: c_int,
    pub freq: c_int,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct GamepadSnapshot {
    pub connected: bool,
    pub buttons_mask: u32,
    pub left_trigger: f64,
    pub right_trigger: f64,
    pub left_thumb_x: f64,
    pub left_thumb_y: f64,
    pub right_thumb_x: f64,
    pub right_thumb_y: f64,
}

/// Une touche tenue, au format `GameInputKeyState` (scan code Windows,
/// point de code Unicode, touche virtuelle).
#[derive(Debug, Default, Clone, Copy)]
pub struct KeySnapshot {
    pub scan_code: u32,
    pub code_point: u32,
    pub virtual_key: u8,
}

/// Table `SDL_Scancode (USB HID) -> (VK Windows, scan code set 1)` pour les
/// touches utiles au titre. Les flèches portent le préfixe étendu 0xE0.
fn windows_key(sdl: usize) -> Option<(u8, u32, u32)> {
    // (touche virtuelle, scan code, point de code)
    let letter_scan = [
        0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18,
        0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
    ];
    match sdl {
        4..=29 => {
            let i = sdl - 4;
            let vk = b'A' + i as u8;
            Some((vk, letter_scan[i], u32::from(vk)))
        }
        30..=38 => {
            let vk = b'1' + (sdl - 30) as u8;
            Some((vk, 0x02 + (sdl - 30) as u32, u32::from(vk)))
        }
        39 => Some((b'0', 0x0B, u32::from(b'0'))),
        40 => Some((0x0D, 0x1C, 0x0D)), // Entrée
        41 => Some((0x1B, 0x01, 0x1B)), // Échap
        42 => Some((0x08, 0x0E, 0x08)), // Retour arrière
        43 => Some((0x09, 0x0F, 0x09)), // Tab
        44 => Some((0x20, 0x39, 0x20)), // Espace
        45 => Some((0xBD, 0x0C, u32::from(b'-'))),
        46 => Some((0xBB, 0x0D, u32::from(b'='))),
        47 => Some((0xDB, 0x1A, u32::from(b'['))),
        48 => Some((0xDD, 0x1B, u32::from(b']'))),
        49 => Some((0xDC, 0x2B, u32::from(b'\\'))),
        51 => Some((0xBA, 0x27, u32::from(b';'))),
        52 => Some((0xDE, 0x28, u32::from(b'\''))),
        53 => Some((0xC0, 0x29, u32::from(b'`'))),
        54 => Some((0xBC, 0x33, u32::from(b','))),
        55 => Some((0xBE, 0x34, u32::from(b'.'))),
        56 => Some((0xBF, 0x35, u32::from(b'/'))),
        79 => Some((0x27, 0xE0_4D, 0)), // flèche droite
        80 => Some((0x25, 0xE0_4B, 0)), // flèche gauche
        81 => Some((0x28, 0xE0_50, 0)), // flèche bas
        82 => Some((0x26, 0xE0_48, 0)), // flèche haut
        _ => None,
    }
}

/// Traduction pure d'un bouton SDL3 (`SDL_GamepadButton`) vers un bit
/// `GameInputGamepadButtons` (identique à `Windows.Gaming.Input.GamepadButtons`).
///
/// Retourne `0` si `pressed` est faux ou si le bouton n'a pas d'équivalent GameInput
/// (ex. le bouton Guide, index 5). La table suit l'enum public :
/// ```text
/// None=0x0000 Menu=0x0001 View=0x0002 A=0x0004 B=0x0008 X=0x0010 Y=0x0020
/// DPadUp=0x0040 DPadDown=0x0080 DPadLeft=0x0100 DPadRight=0x0200
/// LeftShoulder=0x0400 RightShoulder=0x0800 LeftThumbstick=0x1000 RightThumbstick=0x2000
/// ```
pub fn sdl_button_mask(sdl_btn: i32, pressed: bool) -> u32 {
    if !pressed {
        return 0;
    }
    match sdl_btn {
        0 => 0x0004,  // SDL_GAMEPAD_BUTTON_SOUTH (A)
        1 => 0x0008,  // SDL_GAMEPAD_BUTTON_EAST (B)
        2 => 0x0010,  // SDL_GAMEPAD_BUTTON_WEST (X)
        3 => 0x0020,  // SDL_GAMEPAD_BUTTON_NORTH (Y)
        4 => 0x0002,  // SDL_GAMEPAD_BUTTON_BACK (View)
        5 => 0x0000,  // SDL_GAMEPAD_BUTTON_GUIDE (aucun bit GameInput)
        6 => 0x0001,  // SDL_GAMEPAD_BUTTON_START (Menu)
        7 => 0x1000,  // SDL_GAMEPAD_BUTTON_LEFT_STICK (LeftThumbstick)
        8 => 0x2000,  // SDL_GAMEPAD_BUTTON_RIGHT_STICK (RightThumbstick)
        9 => 0x0400,  // SDL_GAMEPAD_BUTTON_LEFT_SHOULDER
        10 => 0x0800, // SDL_GAMEPAD_BUTTON_RIGHT_SHOULDER
        11 => 0x0040, // SDL_GAMEPAD_BUTTON_DPAD_UP
        12 => 0x0080, // SDL_GAMEPAD_BUTTON_DPAD_DOWN
        13 => 0x0100, // SDL_GAMEPAD_BUTTON_DPAD_LEFT
        14 => 0x0200, // SDL_GAMEPAD_BUTTON_DPAD_RIGHT
        _ => 0,
    }
}

type SdlInitFn = unsafe extern "C" fn(u32) -> bool;
type SdlGetErrorFn = unsafe extern "C" fn() -> *const c_char;
type SdlCreateWindowFn = unsafe extern "C" fn(*const c_char, c_int, c_int, u64) -> *mut c_void;
type SdlDestroyWindowFn = unsafe extern "C" fn(*mut c_void);
type SdlPollEventFn = unsafe extern "C" fn(*mut u8) -> bool;
type SdlVkLoadLibraryFn = unsafe extern "C" fn(*const c_char) -> bool;
type SdlVkGetExtsFn = unsafe extern "C" fn(*mut u32) -> *const *const c_char;
type SdlVkCreateSurfaceFn = unsafe extern "C" fn(*mut c_void, u64, *const c_void, *mut u64) -> bool;
type SdlOpenAudioStreamFn =
    unsafe extern "C" fn(u32, *const SdlAudioSpec, *const c_void, *mut c_void) -> *mut c_void;
type SdlResumeAudioFn = unsafe extern "C" fn(*mut c_void) -> bool;
type SdlPutAudioFn = unsafe extern "C" fn(*mut c_void, *const c_void, c_int) -> bool;
type SdlDestroyAudioFn = unsafe extern "C" fn(*mut c_void);
type SdlGetGamepadsFn = unsafe extern "C" fn(*mut c_int) -> *mut u32;
type SdlOpenGamepadFn = unsafe extern "C" fn(u32) -> *mut c_void;
type SdlGetGamepadButtonFn = unsafe extern "C" fn(*mut c_void, c_int) -> bool;
type SdlGetGamepadAxisFn = unsafe extern "C" fn(*mut c_void, c_int) -> i16;
type SdlRumbleGamepadFn = unsafe extern "C" fn(*mut c_void, u16, u16, u32) -> bool;
type SdlGetKeyboardStateFn = unsafe extern "C" fn(*mut c_int) -> *const u8;
type SdlPumpEventsFn = unsafe extern "C" fn();
type SdlFreeFn = unsafe extern "C" fn(*mut c_void);

// API "joystick" brute de SDL3 (repli quand `SDL_GetGamepads` ne remonte aucune manette
// virtuelle — contrôleur non reconnu par la base de mappings SDL).
type SdlGetJoysticksFn = unsafe extern "C" fn(*mut c_int) -> *mut u32;
type SdlOpenJoystickFn = unsafe extern "C" fn(u32) -> *mut c_void;
type SdlCloseJoystickFn = unsafe extern "C" fn(*mut c_void);
type SdlGetJoystickButtonFn = unsafe extern "C" fn(*mut c_void, c_int) -> bool;
type SdlGetJoystickAxisFn = unsafe extern "C" fn(*mut c_void, c_int) -> i16;
type SdlGetJoystickHatFn = unsafe extern "C" fn(*mut c_void, c_int) -> u8;

/// Bits SDL3 de chapeau de croix directionnelle (`SDL_JoystickHat`).
const SDL_HAT_UP: u8 = 0x01;
const SDL_HAT_DOWN: u8 = 0x04;
const SDL_HAT_LEFT: u8 = 0x08;
const SDL_HAT_RIGHT: u8 = 0x02;

pub struct Sdl3Lib {
    _handle: *mut libc::c_void,
    init: SdlInitFn,
    get_error: SdlGetErrorFn,
    create_window: SdlCreateWindowFn,
    destroy_window: SdlDestroyWindowFn,
    poll_event: SdlPollEventFn,
    vk_load_library: SdlVkLoadLibraryFn,
    vk_get_extensions: SdlVkGetExtsFn,
    vk_create_surface: SdlVkCreateSurfaceFn,
    open_audio_stream: SdlOpenAudioStreamFn,
    resume_audio_device: SdlResumeAudioFn,
    put_audio_data: SdlPutAudioFn,
    destroy_audio_stream: SdlDestroyAudioFn,
    get_gamepads: SdlGetGamepadsFn,
    open_gamepad: SdlOpenGamepadFn,
    get_gamepad_button: SdlGetGamepadButtonFn,
    get_gamepad_axis: SdlGetGamepadAxisFn,
    rumble_gamepad: SdlRumbleGamepadFn,
    get_keyboard_state: Option<SdlGetKeyboardStateFn>,
    pump_events: Option<SdlPumpEventsFn>,
    free: SdlFreeFn,
    // Repli joystick brut (optionnel : ne fait pas échouer le chargement de SDL3).
    get_joysticks: Option<SdlGetJoysticksFn>,
    open_joystick: Option<SdlOpenJoystickFn>,
    close_joystick: Option<SdlCloseJoystickFn>,
    get_joystick_button: Option<SdlGetJoystickButtonFn>,
    get_joystick_axis: Option<SdlGetJoystickAxisFn>,
    get_joystick_hat: Option<SdlGetJoystickHatFn>,
}

// SAFETY: les pointeurs de symboles résolus via `dlsym` sur `libSDL3.so.0` sont statiques.
unsafe impl Send for Sdl3Lib {}
unsafe impl Sync for Sdl3Lib {}

static SDL3: OnceLock<Option<Sdl3Lib>> = OnceLock::new();

impl Sdl3Lib {
    /// Charge `libSDL3.so.0` dynamiquement (singleton global, sans dépendance compile-time C).
    pub fn load() -> Option<&'static Self> {
        SDL3.get_or_init(Self::load_internal).as_ref()
    }

    fn load_internal() -> Option<Self> {
        let candidates = [c"libSDL3.so.0", c"libSDL3.so"];
        let mut handle = ptr::null_mut();
        for name in candidates {
            // SAFETY: `dlopen` standard POSIX sur une bibliothèque système connue.
            handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if !handle.is_null() {
                break;
            }
        }
        if handle.is_null() {
            sb_warn!(
                "sdl3",
                "libSDL3.so.0 introuvable ; bascule en mode headless"
            );
            return None;
        }

        unsafe fn sym<T: Copy>(h: *mut libc::c_void, name: &CStr) -> Option<T> {
            // SAFETY: `h` est un handle `dlopen` valide et `name` est terminé par nul.
            let p = unsafe { libc::dlsym(h, name.as_ptr()) };
            if p.is_null() {
                None
            } else {
                // SAFETY: la signature cible `T` correspond au symbole C SDL3 documenté.
                Some(unsafe { core::mem::transmute_copy(&p) })
            }
        }

        // SAFETY: chargement de chaque point d'entrée officiel SDL3.
        unsafe {
            let lib = Self {
                _handle: handle,
                init: sym(handle, c"SDL_Init")?,
                get_error: sym(handle, c"SDL_GetError")?,
                create_window: sym(handle, c"SDL_CreateWindow")?,
                destroy_window: sym(handle, c"SDL_DestroyWindow")?,
                poll_event: sym(handle, c"SDL_PollEvent")?,
                vk_load_library: sym(handle, c"SDL_Vulkan_LoadLibrary")?,
                vk_get_extensions: sym(handle, c"SDL_Vulkan_GetInstanceExtensions")?,
                vk_create_surface: sym(handle, c"SDL_Vulkan_CreateSurface")?,
                open_audio_stream: sym(handle, c"SDL_OpenAudioDeviceStream")?,
                resume_audio_device: sym(handle, c"SDL_ResumeAudioStreamDevice")?,
                put_audio_data: sym(handle, c"SDL_PutAudioStreamData")?,
                destroy_audio_stream: sym(handle, c"SDL_DestroyAudioStream")?,
                get_gamepads: sym(handle, c"SDL_GetGamepads")?,
                open_gamepad: sym(handle, c"SDL_OpenGamepad")?,
                get_gamepad_button: sym(handle, c"SDL_GetGamepadButton")?,
                get_gamepad_axis: sym(handle, c"SDL_GetGamepadAxis")?,
                rumble_gamepad: sym(handle, c"SDL_RumbleGamepad")?,
                get_keyboard_state: sym(handle, c"SDL_GetKeyboardState"),
                pump_events: sym(handle, c"SDL_PumpEvents"),
                free: sym(handle, c"SDL_free")?,
                // Repli joystick : résolu en « best effort » sans faire échouer le chargement.
                get_joysticks: sym(handle, c"SDL_GetJoysticks"),
                open_joystick: sym(handle, c"SDL_OpenJoystick"),
                close_joystick: sym(handle, c"SDL_CloseJoystick"),
                get_joystick_button: sym(handle, c"SDL_GetJoystickButton"),
                get_joystick_axis: sym(handle, c"SDL_GetJoystickAxis"),
                get_joystick_hat: sym(handle, c"SDL_GetJoystickHat"),
            };
            sb_info!("sdl3", "libSDL3.so.0 chargée dynamiquement");
            Some(lib)
        }
    }

    pub fn last_error(&self) -> String {
        // SAFETY: `SDL_GetError` retourne toujours une chaîne C valide.
        let p = unsafe { (self.get_error)() };
        if p.is_null() {
            String::new()
        } else {
            // SAFETY: chaîne C non-nulle.
            unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
        }
    }

    pub fn init_subsystems(&self, flags: u32) -> bool {
        // SAFETY: `SDL_Init` officiel SDL3.
        let ok = unsafe { (self.init)(flags) };
        if !ok {
            sb_warn!(
                "sdl3",
                "SDL_Init({flags:#x}) a échoué : {}",
                self.last_error()
            );
        }
        ok
    }

    /// Extensions d'instance Vulkan requises par SDL3 pour créer une surface.
    ///
    /// `SDL_Vulkan_GetInstanceExtensions` suppose le sous-système vidéo initialisé et la
    /// bibliothèque Vulkan chargée ; sans cela SDL déréférence un périphérique vidéo NULL et le
    /// processus plante. On initialise donc la vidéo (comptée par références : `SDL_Init` est sans
    /// danger si la fenêtre l'initialise aussi plus tard) et on charge Vulkan d'abord. Sans
    /// affichage disponible, retourne une liste vide : le rendu reste possible hors fenêtre.
    pub fn vulkan_instance_extensions(&self) -> Vec<CString> {
        if !self.init_subsystems(SDL_INIT_VIDEO) {
            sb_warn!(
                "sdl3",
                "vidéo SDL3 indisponible : aucune extension de surface Vulkan (rendu hors fenêtre)"
            );
            return Vec::new();
        }
        // SAFETY: `SDL_Vulkan_LoadLibrary(NULL)` charge le chargeur Vulkan par défaut ; la vidéo
        // est initialisée.
        if !unsafe { (self.vk_load_library)(ptr::null()) } {
            sb_warn!(
                "sdl3",
                "SDL_Vulkan_LoadLibrary a échoué : {} (aucune extension de surface Vulkan)",
                self.last_error()
            );
            return Vec::new();
        }
        let mut count = 0u32;
        // SAFETY: `SDL_Vulkan_GetInstanceExtensions` remplit `count` et retourne un tableau statique.
        let ptrs = unsafe { (self.vk_get_extensions)(&mut count) };
        if ptrs.is_null() || count == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count as usize {
            // SAFETY: `i < count`.
            let s_ptr = unsafe { *ptrs.add(i) };
            if !s_ptr.is_null() {
                // SAFETY: chaîne C valide fournie par SDL3.
                out.push(unsafe { CStr::from_ptr(s_ptr) }.to_owned());
            }
        }
        out
    }

    /// Initialise une fois le sous-système manette (`SDL_Init` est refcompté et sans danger si la
    /// fenêtre l'initialise aussi). Retourne `false` si SDL refuse : aucun accès manette alors.
    fn ensure_gamepad_subsystem(&self) -> bool {
        static READY: OnceLock<bool> = OnceLock::new();
        *READY.get_or_init(|| self.init_subsystems(SDL_INIT_GAMEPAD))
    }

    /// Lit l'état instantané de la première manette connectée (Wayland/evdev via SDL3).
    ///
    /// Essaye d'abord le chemin « gamepad virtuel » (`SDL_GetGamepads`) qui fournit les axes
    /// et boutons normalisés. Si SDL3 ne remonte aucune manette virtuelle (contrôleur sans
    /// mapping connu), bascule sur le chemin « joystick brut » (`SDL_GetJoysticks`) avec un
    /// mapping manuel best-effort (voir [`Self::poll_primary_joystick`]).
    pub fn poll_primary_gamepad(&self) -> GamepadSnapshot {
        if !self.ensure_gamepad_subsystem() {
            return GamepadSnapshot::default();
        }
        let mut snap = self
            .poll_primary_gamepad_via_gamepad()
            .or_else(|| self.poll_primary_joystick())
            .unwrap_or_default();
        self.merge_keyboard(&mut snap);
        snap
    }

    /// Pompes SDL périodiquement depuis la boucle d'entrée : sans `PresentX`, les
    /// événements clavier ne seraient jamais intégrés à `SDL_GetKeyboardState`.
    fn pump_events_throttled(&self) {
        static N: AtomicU64 = AtomicU64::new(0);
        if N.fetch_add(1, Ordering::Relaxed) & 0xFFF != 0 {
            return;
        }
        if let Some(pump) = self.pump_events {
            // SAFETY: `SDL_PumpEvents` officiel SDL3.
            unsafe { pump() };
        }
    }

    /// Touches actuellement tenues, mappées vers les codes Windows que lit le
    /// titre (scan code set 1, touche virtuelle).
    pub fn pressed_keys(&self) -> Vec<KeySnapshot> {
        self.pump_events_throttled();
        let Some(get) = self.get_keyboard_state else {
            return Vec::new();
        };
        let mut n: c_int = 0;
        // SAFETY: `SDL_GetKeyboardState` retourne un tableau SDL interne de `n` octets.
        let ptr = unsafe { get(&mut n) };
        if ptr.is_null() || n <= 0 {
            return Vec::new();
        }
        let n = (n as usize).min(512);
        let mut keys = Vec::new();
        for sdl in 0..n {
            // SAFETY: `sdl < n` et `ptr` couvre `n` octets.
            if unsafe { *ptr.add(sdl) } == 0 {
                continue;
            }
            if let Some((virtual_key, scan_code, code_point)) = windows_key(sdl) {
                keys.push(KeySnapshot {
                    scan_code,
                    code_point,
                    virtual_key,
                });
            }
        }
        keys
    }

    /// Repli clavier : la manette « virtuelle » suit les touches, comme VIctory.
    /// Entrée = A, Retour arrière = B, flèches = croix, W/A/S/D = stick gauche,
    /// I/J/K/L = stick droit, Z/C = gâchettes, Q/E = LB/RB, F/H = clics de stick,
    /// Échap = Menu, Tab = View.
    fn merge_keyboard(&self, snap: &mut GamepadSnapshot) {
        self.pump_events_throttled();
        let Some(get) = self.get_keyboard_state else {
            return;
        };
        let mut n: c_int = 0;
        // SAFETY: `SDL_GetKeyboardState` retourne un tableau SDL interne de `n` octets.
        let ptr = unsafe { get(&mut n) };
        if ptr.is_null() || n < 83 {
            return;
        }
        // SAFETY: les indices utilisés sont < n (SDL_SCANCODE_RIGHT max 79..82).
        let on = |sc: usize| unsafe { *ptr.add(sc) != 0 };
        let mut mask = 0u32;
        let mut any = false;
        let mut key = |sc: usize, bit: u32| {
            if on(sc) {
                any = true;
                mask |= bit;
            }
        };
        key(40, 0x0004); // Entrée -> A
        key(42, 0x0008); // Retour arrière -> B
        key(27, 0x0010); // X
        key(28, 0x0020); // Y
        key(82, 0x0040); // flèche haut
        key(81, 0x0080); // flèche bas
        key(80, 0x0100); // flèche gauche
        key(79, 0x0200); // flèche droite
        key(20, 0x0400); // Q -> LB
        key(8, 0x0800); // E -> RB
        key(9, 0x1000); // F -> clic stick gauche
        key(11, 0x2000); // H -> clic stick droit
        key(41, 0x0001); // Échap -> Menu
        key(43, 0x0002); // Tab -> View
        snap.buttons_mask |= mask;
        let axis = |pos: usize, neg: usize| f64::from(on(pos)) - f64::from(on(neg));
        snap.left_thumb_x = (snap.left_thumb_x + axis(7, 4)).clamp(-1.0, 1.0); // D / A
        snap.left_thumb_y = (snap.left_thumb_y + axis(26, 22)).clamp(-1.0, 1.0); // W / S
        snap.right_thumb_x = (snap.right_thumb_x + axis(15, 13)).clamp(-1.0, 1.0); // L / J
        snap.right_thumb_y = (snap.right_thumb_y + axis(12, 14)).clamp(-1.0, 1.0); // I / K
        if on(29) {
            snap.left_trigger = 1.0; // Z
            any = true;
        }
        if on(6) {
            snap.right_trigger = 1.0; // C
            any = true;
        }
        for sc in [7, 4, 26, 22, 15, 13, 12, 14] {
            any |= on(sc);
        }
        snap.connected |= any;
    }

    /// Chemin normal : première manette virtuelle SDL (`SDL_Gamepad`).
    fn poll_primary_gamepad_via_gamepad(&self) -> Option<GamepadSnapshot> {
        let mut count: c_int = 0;
        // SAFETY: `SDL_GetGamepads` retourne un tableau alloué par SDL à libérer via `SDL_free`.
        let ids = unsafe { (self.get_gamepads)(&mut count) };
        if ids.is_null() || count <= 0 {
            if !ids.is_null() {
                // SAFETY: libération du tampon `SDL_GetGamepads`.
                unsafe { (self.free)(ids.cast()) };
            }
            return None;
        }

        // SAFETY: `count > 0`.
        let first_id = unsafe { *ids };
        // SAFETY: libération du tampon `SDL_GetGamepads`.
        unsafe { (self.free)(ids.cast()) };

        // SAFETY: ouvre/récupère la manette identifiée par `first_id`.
        let pad = unsafe { (self.open_gamepad)(first_id) };
        if pad.is_null() {
            return None;
        }

        let norm_axis = |axis: c_int| -> f64 {
            // SAFETY: `pad` est un `SDL_Gamepad*` valide.
            let raw = unsafe { (self.get_gamepad_axis)(pad, axis) };
            (f64::from(raw) / 32767.0).clamp(-1.0, 1.0)
        };
        let norm_trigger = |axis: c_int| -> f64 {
            // SAFETY: `pad` est un `SDL_Gamepad*` valide.
            let raw = unsafe { (self.get_gamepad_axis)(pad, axis) };
            (f64::from(raw) / 32767.0).clamp(0.0, 1.0)
        };

        let mut mask = 0u32;
        for sdl_btn in 0..=14 {
            // SAFETY: `pad` valide.
            let pressed = unsafe { (self.get_gamepad_button)(pad, sdl_btn) };
            mask |= sdl_button_mask(sdl_btn, pressed);
        }

        Some(GamepadSnapshot {
            connected: true,
            buttons_mask: mask,
            left_thumb_x: norm_axis(0),
            left_thumb_y: -norm_axis(1),
            right_thumb_x: norm_axis(2),
            right_thumb_y: -norm_axis(3),
            left_trigger: norm_trigger(4),
            right_trigger: norm_trigger(5),
        })
    }

    /// Repli « joystick brut » : utilisé quand `SDL_GetGamepads` ne remonte aucune manette
    /// virtuelle (contrôleur absent de la base de mappings SDL). SDL3 expose alors le contrôleur
    /// comme simple `SDL_Joystick` avec des axes/boutons/chapeaux **non normalisés**.
    ///
    /// Mapping retenu (best-effort, convention la plus répandue sur PC — contrôleurs Xbox et
    /// clones exposés en evdev) :
    /// - boutons bruts : 0=A, 1=B, 2=X, 3=Y, 4=LB, 5=RB, 6=View, 7=Menu, 8=LS, 9=RS ;
    /// - axes : 0=stick gauche X, 1=stick gauche Y, 2=gâchette gauche, 3=stick droit X,
    ///   4=stick droit Y, 5=gâchette droite ;
    /// - croix directionnelle : chapeau 0 (bits `SDL_HAT_*`), sinon boutons 11..14.
    ///
    /// Ce mapping est volontairement documenté comme une heuristique : les contrôleurs
    /// PlayStation (DualSense/DualShock) exposent un ordre d'axes/boutons différent et sont en
    /// pratique déjà reconnus comme gamepads par SDL3, donc ils n'empruntent pas ce chemin.
    fn poll_primary_joystick(&self) -> Option<GamepadSnapshot> {
        let get_joysticks = self.get_joysticks?;
        let open_joystick = self.open_joystick?;
        let close_joystick = self.close_joystick?;
        let get_joystick_button = self.get_joystick_button?;
        let get_joystick_axis = self.get_joystick_axis?;
        let get_joystick_hat = self.get_joystick_hat?;

        let mut count: c_int = 0;
        // SAFETY: `SDL_GetJoysticks` retourne un tableau alloué par SDL à libérer via `SDL_free`.
        let ids = unsafe { (get_joysticks)(&mut count) };
        if ids.is_null() || count <= 0 {
            if !ids.is_null() {
                // SAFETY: libération du tampon `SDL_GetJoysticks`.
                unsafe { (self.free)(ids.cast()) };
            }
            return None;
        }
        // SAFETY: `count > 0`.
        let first_id = unsafe { *ids };
        // SAFETY: libération du tampon `SDL_GetJoysticks`.
        unsafe { (self.free)(ids.cast()) };

        // SAFETY: ouvre le joystick identifié par `first_id`.
        let joy = unsafe { (open_joystick)(first_id) };
        if joy.is_null() {
            return None;
        }

        let raw_axis = |axis: c_int| -> i16 {
            // SAFETY: `joy` est un `SDL_Joystick*` valide.
            unsafe { (get_joystick_axis)(joy, axis) }
        };
        let norm_axis = |raw: i16| -> f64 { (f64::from(raw) / 32767.0).clamp(-1.0, 1.0) };
        let norm_trigger = |raw: i16| -> f64 { (f64::from(raw) / 32767.0).clamp(0.0, 1.0) };

        // Boutons bruts → bits `GameInputGamepadButtons`.
        let btn_bit = [
            0x0004, // 0: A
            0x0008, // 1: B
            0x0010, // 2: X
            0x0020, // 3: Y
            0x0400, // 4: LB
            0x0800, // 5: RB
            0x0002, // 6: View
            0x0001, // 7: Menu
            0x1000, // 8: LS
            0x2000, // 9: RS
        ];
        let mut mask = 0u32;
        for (i, &bit) in btn_bit.iter().enumerate() {
            // SAFETY: `joy` valide.
            if unsafe { (get_joystick_button)(joy, i as c_int) } {
                mask |= bit;
            }
        }

        // Croix directionnelle : chapeau 0 prioritaire, sinon boutons bruts 11..14.
        // SAFETY: `joy` valide ; un chapeau absent renvoie `SDL_HAT_CENTERED` (0) sans faute.
        let hat = unsafe { (get_joystick_hat)(joy, 0) };
        if hat != 0 {
            if hat & SDL_HAT_UP != 0 {
                mask |= 0x0040;
            }
            if hat & SDL_HAT_DOWN != 0 {
                mask |= 0x0080;
            }
            if hat & SDL_HAT_LEFT != 0 {
                mask |= 0x0100;
            }
            if hat & SDL_HAT_RIGHT != 0 {
                mask |= 0x0200;
            }
        } else {
            // Boutons 11..14 = DPad (haut/bas/gauche/droite).
            let dpad = [(11, 0x0040), (12, 0x0080), (13, 0x0100), (14, 0x0200)];
            for (btn, bit) in dpad {
                // SAFETY: `joy` valide.
                if unsafe { (get_joystick_button)(joy, btn) } {
                    mask |= bit;
                }
            }
        }

        let snap = GamepadSnapshot {
            connected: true,
            buttons_mask: mask,
            left_thumb_x: norm_axis(raw_axis(0)),
            left_thumb_y: -norm_axis(raw_axis(1)),
            right_thumb_x: norm_axis(raw_axis(3)),
            right_thumb_y: -norm_axis(raw_axis(4)),
            left_trigger: norm_trigger(raw_axis(2)),
            right_trigger: norm_trigger(raw_axis(5)),
        };

        // SAFETY: `joy` provient de `SDL_OpenJoystick`.
        unsafe { (close_joystick)(joy) };
        Some(snap)
    }

    pub fn rumble_primary_gamepad(&self, low_freq: u16, high_freq: u16, duration_ms: u32) {
        if !self.ensure_gamepad_subsystem() {
            return;
        }
        let mut count: c_int = 0;
        // SAFETY: `SDL_GetGamepads`.
        let ids = unsafe { (self.get_gamepads)(&mut count) };
        if ids.is_null() {
            return;
        }
        if count > 0 {
            // SAFETY: `count > 0`.
            let first_id = unsafe { *ids };
            let pad = unsafe { (self.open_gamepad)(first_id) };
            if !pad.is_null() {
                // SAFETY: `pad` valide.
                let _ = unsafe { (self.rumble_gamepad)(pad, low_freq, high_freq, duration_ms) };
            }
        }
        // SAFETY: libération du tableau `SDL_GetGamepads`.
        unsafe { (self.free)(ids.cast()) };
    }
}

pub struct Sdl3Window {
    lib: &'static Sdl3Lib,
    raw: *mut c_void,
    pub width: u32,
    pub height: u32,
    pub should_close: bool,
}

// SAFETY: accédé sous verrou depuis le thread principal de rendu.
unsafe impl Send for Sdl3Window {}

impl Sdl3Window {
    pub fn new(title: &str, width: u32, height: u32) -> Option<Self> {
        let lib = Sdl3Lib::load()?;
        if !lib.init_subsystems(SDL_INIT_VIDEO | SDL_INIT_GAMEPAD) {
            return None;
        }
        let c_title = CString::new(title).unwrap_or_default();
        // SAFETY: `SDL_CreateWindow` avec drapeau `SDL_WINDOW_VULKAN`.
        let raw = unsafe {
            (lib.create_window)(
                c_title.as_ptr(),
                width as c_int,
                height as c_int,
                SDL_WINDOW_VULKAN | SDL_WINDOW_RESIZABLE,
            )
        };
        if raw.is_null() {
            sb_warn!("sdl3", "SDL_CreateWindow a échoué : {}", lib.last_error());
            return None;
        }
        sb_info!(
            "sdl3",
            "fenêtre Vulkan Wayland/SDL3 créée ({width}x{height}) : '{title}'"
        );
        Some(Self {
            lib,
            raw,
            width,
            height,
            should_close: false,
        })
    }

    pub fn create_vulkan_surface(
        &self,
        vk_instance: ash::vk::Instance,
    ) -> Option<ash::vk::SurfaceKHR> {
        use ash::vk::Handle;
        let mut raw_surface: u64 = 0;
        // SAFETY: `self.raw` est un `SDL_Window*` Vulkan valide et `vk_instance` est une `VkInstance`.
        let ok = unsafe {
            (self.lib.vk_create_surface)(
                self.raw,
                vk_instance.as_raw(),
                ptr::null(),
                &mut raw_surface,
            )
        };
        if !ok || raw_surface == 0 {
            sb_warn!(
                "sdl3",
                "SDL_Vulkan_CreateSurface a échoué : {}",
                self.lib.last_error()
            );
            return None;
        }
        Some(ash::vk::SurfaceKHR::from_raw(raw_surface))
    }

    /// Pompe les événements SDL3 (clavier / fermeture de fenêtre). Retourne `false` si fermeture demandée.
    pub fn poll_events(&mut self) -> bool {
        let mut event = [0u8; 128];
        // SAFETY: `SDL_Event` fait au maximum 128 octets en SDL3.
        while unsafe { (self.lib.poll_event)(event.as_mut_ptr()) } {
            let ev_type = u32::from_ne_bytes([event[0], event[1], event[2], event[3]]);
            if ev_type == SDL_EVENT_QUIT || ev_type == SDL_EVENT_WINDOW_CLOSE_REQUESTED {
                sb_debug!("sdl3", "événement fermeture fenêtre reçu ({ev_type:#x})");
                self.should_close = true;
            }
        }
        !self.should_close
    }
}

impl Drop for Sdl3Window {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` provient de `SDL_CreateWindow`.
            unsafe { (self.lib.destroy_window)(self.raw) };
            self.raw = ptr::null_mut();
        }
    }
}

/// Flux audio temps réel SDL3 → PipeWire pour `XAudio2_9`.
pub struct Sdl3AudioStream {
    lib: &'static Sdl3Lib,
    raw: *mut c_void,
}

// SAFETY: utilisé sous verrou depuis les appels `IXAudio2SourceVoice::SubmitSourceBuffer`.
unsafe impl Send for Sdl3AudioStream {}

impl Sdl3AudioStream {
    pub fn open_pcm(channels: u32, sample_rate: u32, is_float: bool) -> Option<Self> {
        let lib = Sdl3Lib::load()?;
        if !lib.init_subsystems(SDL_INIT_AUDIO) {
            return None;
        }
        let spec = SdlAudioSpec {
            format: if is_float {
                SDL_AUDIO_F32LE
            } else {
                SDL_AUDIO_S16LE
            },
            channels: channels.clamp(1, 8) as c_int,
            freq: sample_rate.clamp(8000, 192_000) as c_int,
        };
        // SAFETY: `SDL_OpenAudioDeviceStream` officiel SDL3.
        let raw = unsafe {
            (lib.open_audio_stream)(
                SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK,
                &spec,
                ptr::null(),
                ptr::null_mut(),
            )
        };
        if raw.is_null() {
            sb_warn!(
                "sdl3",
                "SDL_OpenAudioDeviceStream a échoué : {}",
                lib.last_error()
            );
            return None;
        }
        // SAFETY: démarre immédiatement la lecture sur le périphérique PipeWire par défaut.
        let _ = unsafe { (lib.resume_audio_device)(raw) };
        sb_info!(
            "sdl3",
            "flux audio PipeWire/SDL3 ouvert ({channels} ch, {sample_rate} Hz, float={is_float})"
        );
        Some(Self { lib, raw })
    }

    pub fn push_bytes(&self, data: &[u8]) {
        if data.is_empty() || self.raw.is_null() {
            return;
        }
        // SAFETY: `self.raw` est un `SDL_AudioStream*` valide et `data` est lisible.
        let _ = unsafe {
            (self.lib.put_audio_data)(self.raw, data.as_ptr().cast(), data.len() as c_int)
        };
    }
}

impl Drop for Sdl3AudioStream {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` provient de `SDL_OpenAudioDeviceStream`.
            unsafe { (self.lib.destroy_audio_stream)(self.raw) };
            self.raw = ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Régression : interroger les extensions Vulkan avant toute initialisation de SDL faisait
    /// planter le processus (périphérique vidéo NULL dans SDL). Le pilote vidéo `dummy` rend le test
    /// indépendant de tout affichage ; le résultat peut être vide, mais ne doit jamais planter.
    #[test]
    fn vulkan_instance_extensions_before_any_sdl_init_does_not_crash() {
        // SAFETY: variable lue uniquement par SDL, positionnée avant tout appel SDL de ce test.
        unsafe { std::env::set_var("SDL_VIDEODRIVER", "dummy") };
        let Some(lib) = Sdl3Lib::load() else {
            return; // libSDL3 absente : rien à vérifier
        };
        let _exts = lib.vulkan_instance_extensions();
        // Un second appel (vidéo déjà initialisée) doit aussi réussir.
        let _again = lib.vulkan_instance_extensions();
    }

    /// Les accès manette initialisent eux-mêmes le sous-système : aucun plantage sans `SDL_Init`.
    #[test]
    fn gamepad_access_without_prior_init_does_not_crash() {
        // SAFETY: variable lue uniquement par SDL avant son initialisation.
        unsafe { std::env::set_var("SDL_VIDEODRIVER", "dummy") };
        let Some(lib) = Sdl3Lib::load() else {
            return;
        };
        let snap = lib.poll_primary_gamepad();
        lib.rumble_primary_gamepad(0, 0, 1);
        let _ = snap.connected;
    }

    /// Régression du mapping des boutons SDL3 → `GameInputGamepadButtons` : les index 7..10
    /// (joysticks/gâchettes) doivent pointer vers `LeftThumbstick`/`RightThumbstick`/
    /// `LeftShoulder`/`RightShoulder`, sans collision avec les bits DPad.
    #[test]
    fn sdl_button_mask_matches_gameinput_gamepad_buttons() {
        let cases = [
            (0, 0x0004, "A"),
            (1, 0x0008, "B"),
            (2, 0x0010, "X"),
            (3, 0x0020, "Y"),
            (4, 0x0002, "View"),
            (6, 0x0001, "Menu"),
            (7, 0x1000, "LeftThumbstick"),
            (8, 0x2000, "RightThumbstick"),
            (9, 0x0400, "LeftShoulder"),
            (10, 0x0800, "RightShoulder"),
            (11, 0x0040, "DPadUp"),
            (12, 0x0080, "DPadDown"),
            (13, 0x0100, "DPadLeft"),
            (14, 0x0200, "DPadRight"),
        ];
        for (sdl_btn, expected, name) in cases {
            assert_eq!(
                sdl_button_mask(sdl_btn, true),
                expected,
                "bouton {name} (SDL index {sdl_btn})"
            );
            assert_eq!(sdl_button_mask(sdl_btn, false), 0, "{name} non pressé");
        }
        // Bouton Guide : jamais mappé.
        assert_eq!(sdl_button_mask(5, true), 0);
        // Index hors table : jamais mappé.
        assert_eq!(sdl_button_mask(99, true), 0);
        // Les 15 bits doivent être mutuellement exclusifs (pas de collision DPad/épaules/joysticks).
        let mut seen = 0u32;
        for sdl_btn in 0..=14 {
            let bit = sdl_button_mask(sdl_btn, true);
            if bit != 0 {
                assert_eq!(seen & bit, 0, "collision de bit pour SDL index {sdl_btn}");
                seen |= bit;
            }
        }
    }
}
