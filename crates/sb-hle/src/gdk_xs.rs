//! Fondations HLE natives **Xbox Series X / Scarlett GDK** :
//! - `xmem.dll` (mémoire unifiée `mmap` + `VK_EXT_external_memory_host` via `sb-gpu`),
//! - `xgameruntime.dll` (`XGameRuntimeInitialize`, `XSystemGetDeviceType` = Xbox Series X, `XUser*`, `XTaskQueue*`),
//! - `d3d12_xs.dll` / `d3d12.dll` (`D3D12CreateDevice` sur Vulkan 1.4 `sb-gpu`),
//! - `gameinput.dll` (`GameInputCreate` sur SDL3),
//! - `xcurl.dll` / `libhttpclient.gdk.dll` (mode offline strict par défaut).

#![allow(non_snake_case, unused_variables)]

use core::ffi::c_void;
use std::collections::{HashMap, VecDeque};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex, RwLock};
use sb_common::abi::{
    E_INVALIDARG, E_NOTIMPL, E_POINTER, HResult, S_OK, WIN_FALSE, WIN_TRUE, WinBool,
};
use sb_common::{ffi_guard, sb_debug, sb_info, sb_stub, sb_trace, sb_warn};
use sb_gpu::{GamepadSnapshot, GpuContext, KeySnapshot, Sdl3Lib, UnifiedMemoryManager};
use sb_loader::{ImportSymbol, init_thread_teb, module_manager};
use sb_runtime::profile::LocalUserProfile;

use crate::com::{
    ComHeader, Guid, VtblSlot, com_add_ref, com_query_interface_list, com_release, vslot,
};

const CHANNEL: &str = "gdk_xs";

/// Identifiant officiel GDK `XSystemDeviceType::XboxScarlettAnaconda` (Xbox Series X).
pub const XSYSTEM_DEVICE_XBOX_SERIES_X: u32 = 0x0000_0004;

static UNIFIED_MEM: OnceLock<UnifiedMemoryManager> = OnceLock::new();
static LOCAL_PROFILE: OnceLock<LocalUserProfile> = OnceLock::new();

fn unified_mem() -> &'static UnifiedMemoryManager {
    UNIFIED_MEM.get_or_init(|| {
        let gpu = GpuContext::new(false).ok();
        UnifiedMemoryManager::new(gpu)
    })
}

fn local_profile() -> &'static LocalUserProfile {
    LOCAL_PROFILE.get_or_init(LocalUserProfile::default)
}

pub fn xmem_exports() -> HashMap<&'static str, usize> {
    let mut m = HashMap::new();
    macro_rules! reg {
        ($name:expr, $f:ident) => {
            m.insert($name, $f as *const () as usize);
        };
    }
    reg!("XMemAlloc", XMemAlloc);
    reg!("XMemAllocDefault", XMemAllocDefault);
    reg!("XMemFree", XMemFree);
    reg!("XMemFreeDefault", XMemFreeDefault);
    reg!("XMemSize", XMemSize);
    reg!("XMemSizeDefault", XMemSize);
    reg!("XMemAllocatePhysicalPages", XMemAllocatePhysicalPages);
    reg!("XMemFreePhysicalPages", XMemFreePhysicalPages);
    reg!("XMemMapPhysicalPages", XMemMapPhysicalPages);
    reg!("XMemMapPhysicalPagesScatter", XMemMapPhysicalPagesScatter);
    reg!("XMemTransferMemory", XMemTransferMemory);
    reg!("XMemVirtualAlloc", XMemVirtualAlloc);
    reg!("XMemGetWorkingSetStatistics", XMemGetWorkingSetStatistics);
    reg!("XMemIsToolsMemAvailable", XMemIsToolsMemAvailable);
    reg!("XMemGetWriteWatch", XMemGetWriteWatch);
    reg!("XMemResetWriteWatch", XMemResetWriteWatch);
    m
}

pub fn xgameruntime_exports() -> HashMap<&'static str, usize> {
    let mut m = HashMap::new();
    macro_rules! reg {
        ($name:expr, $f:ident) => {
            m.insert($name, $f as *const () as usize);
        };
    }
    reg!("XGameRuntimeInitialize", XGameRuntimeInitialize);
    reg!("XGameRuntimeUninitialize", XGameRuntimeUninitialize);
    reg!("XSystemGetDeviceType", XSystemGetDeviceType);
    reg!("XUserAddAsync", XUserAddAsync);
    reg!("XUserAddResult", XUserAddResult);
    reg!("XUserCloseHandle", XUserCloseHandle);
    reg!("XUserGetState", XUserGetState);
    reg!("XUserGetId", XUserGetId);
    reg!("XUserGetGamertag", XUserGetGamertag);
    reg!(
        "XPersistentLocalStorageGetPath",
        XPersistentLocalStorageGetPath
    );
    reg!(
        "XPersistentLocalStorageGetPathSize",
        XPersistentLocalStorageGetPathSize
    );
    reg!(
        "XPersistentLocalStorageGetSpaceInfo",
        XPersistentLocalStorageGetSpaceInfo
    );
    reg!("XTaskQueueCreate", XTaskQueueCreate);
    reg!("XTaskQueueCloseHandle", XTaskQueueCloseHandle);
    reg!("XTaskQueueSubmitCallback", XTaskQueueSubmitCallback);
    reg!(
        "XTaskQueueSubmitDelayedCallback",
        XTaskQueueSubmitDelayedCallback
    );
    reg!("XTaskQueueDispatch", XTaskQueueDispatch);
    reg!("XTaskQueueTerminate", XTaskQueueTerminate);
    reg!(
        "XTaskQueueGetCurrentProcessTaskQueue",
        XTaskQueueGetCurrentProcessTaskQueue
    );
    reg!("XAsyncGetStatus", XAsyncGetStatus);
    reg!("XAsyncGetResultSize", XAsyncGetResultSize);
    m
}

pub fn network_offline_exports() -> HashMap<&'static str, usize> {
    let mut m = HashMap::new();
    macro_rules! reg {
        ($name:expr, $f:ident) => {
            m.insert($name, $f as *const () as usize);
        };
    }
    reg!("HCInitialize", HCInitialize);
    reg!("HCCleanup", HCCleanup);
    reg!("HCGlobalGetLibVersion", HCGlobalGetLibVersion);
    reg!("HCHttpCallCreate", HCHttpCallCreate);
    reg!("HCHttpCallCloseHandle", HCHttpCallCloseHandle);
    reg!("HCHttpCallPerformAsync", HCHttpCallPerformAsync);
    reg!("curl_global_init", curl_global_init);
    reg!("curl_global_cleanup", curl_global_cleanup);
    reg!("curl_easy_init", curl_easy_init);
    reg!("curl_easy_setopt", curl_easy_setopt);
    reg!("curl_easy_perform", curl_easy_perform);
    reg!("curl_easy_cleanup", curl_easy_cleanup);
    reg!("curl_easy_getinfo", curl_easy_getinfo);
    reg!("curl_slist_append", curl_slist_append);
    reg!("curl_slist_free_all", curl_slist_free_all);
    reg!("curl_multi_init", curl_multi_init);
    reg!("curl_multi_cleanup", curl_multi_cleanup);
    m
}

pub fn gameinput_exports() -> HashMap<&'static str, usize> {
    let mut m = HashMap::new();
    m.insert("GameInputCreate", GameInputCreate as *const () as usize);
    m
}

pub fn fsr_exports() -> HashMap<&'static str, usize> {
    let mut m = HashMap::new();
    macro_rules! reg {
        ($name:expr, $f:ident) => {
            m.insert($name, $f as *const () as usize);
        };
    }
    reg!("ffxCreateContext", ffxCreateContext);
    reg!("ffxDestroyContext", ffxDestroyContext);
    reg!("ffxConfigure", ffxConfigure);
    reg!("ffxQuery", ffxQuery);
    reg!("ffxDispatch", ffxDispatch);
    reg!("ffxGetInterface", ffxGetInterface);
    reg!("ffxFsr2ContextCreate", ffxFsr2ContextCreate);
    reg!("ffxFsr2ContextDispatch", ffxFsr2ContextDispatch);
    reg!("ffxFsr2ContextDestroy", ffxFsr2ContextDestroy);
    reg!("ffxFsr3ContextCreate", ffxFsr2ContextCreate);
    reg!("ffxFsr3ContextDispatch", ffxFsr2ContextDispatch);
    reg!("ffxFsr3ContextDestroy", ffxFsr2ContextDestroy);
    m
}

pub fn bvh_exports() -> HashMap<&'static str, usize> {
    let mut m = HashMap::new();
    m.insert(
        "D3D12GetRaytracingAccelerationStructurePrebuildInfo",
        XboxBvhGetPrebuildInfo as *const () as usize,
    );
    m.insert(
        "XboxBvhGetPrebuildInfo",
        XboxBvhGetPrebuildInfo as *const () as usize,
    );
    m.insert("XboxBvhBuild", XboxBvhBuild as *const () as usize);
    macro_rules! reg {
        ($name:expr, $f:ident) => {
            m.insert($name, $f as *const () as usize);
        };
    }
    reg!(
        "??0XboxBvhBuilder@@QEAA@PEAUID3D12Device11@@_N@Z",
        XboxBvhBuilder_ctor
    );
    reg!("??1XboxBvhBuilder@@QEAA@XZ", XboxBvhBuilder_dtor);
    reg!(
        "?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList6@@IPEBUD3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2@@@Z",
        XboxBvhBuilder_BuildBatched2X
    );
    reg!(
        "?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@_K1W4D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE@@@Z",
        XboxBvhBuilder_Copy
    );
    reg!(
        "?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@QEAAXPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS@@PEBUD3D12XBOX_XDXR_STREAM_DESC@@PEAUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO@@@Z",
        XboxBvhBuilder_GetPrebuildInfo
    );
    reg!(
        "?RehydrateRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAJPEAUID3D12GraphicsCommandList8@@IPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@PEB_K@Z",
        XboxBvhBuilder_RehydrateBatched2X
    );
    reg!(
        "?Set64BitMortonCodes@XboxBvhBuilder@@QEAAX_N@Z",
        XboxBvhBuilder_Set64BitMortonCodes
    );
    m
}

pub fn bink_exports() -> HashMap<&'static str, usize> {
    let mut m = HashMap::new();
    m.insert("BinkOpen", BinkOpen as *const () as usize);
    m.insert("BinkClose", BinkClose as *const () as usize);
    m.insert("BinkDoFrame", BinkDoFrame as *const () as usize);
    m.insert("BinkWait", BinkWait as *const () as usize);
    m.insert("BinkNextFrame", BinkNextFrame as *const () as usize);
    m
}

// ---------- xmem.dll (Mémoire unifiée zéro-copie Vulkan) ----------

/// Cache de l'adresse de la structure exportée `__XMemAllocationHooks__` dans le module PE
/// principal pour éviter de verrouiller `ModuleManager` et d'allouer un `String` à chaque
/// appel `XMemAlloc`/`XMemFree`.
static CACHED_XMEM_HOOKS_BASE: AtomicUsize = AtomicUsize::new(0);
static CACHED_XMEM_HOOKS_ADDR: AtomicUsize = AtomicUsize::new(0);
static CACHED_XMEM_ALLOC_HOOK: AtomicUsize = AtomicUsize::new(0);
static CACHED_XMEM_FREE_HOOK: AtomicUsize = AtomicUsize::new(0);

fn lookup_xmem_hooks_addr() -> Option<usize> {
    let mm = module_manager();
    let main_base = mm.main_module_base();
    if main_base == 0 {
        return None;
    }
    if CACHED_XMEM_HOOKS_BASE.load(Ordering::Acquire) == main_base {
        let addr = CACHED_XMEM_HOOKS_ADDR.load(Ordering::Relaxed);
        return (addr != 0).then_some(addr);
    }
    let hooks_addr = mm
        .get_proc_address(
            main_base,
            &ImportSymbol::Name("__XMemAllocationHooks__".to_string()),
        )
        .filter(|&a| mm.find_by_address(a).is_some())
        .unwrap_or(0);
    CACHED_XMEM_HOOKS_ADDR.store(hooks_addr, Ordering::Relaxed);
    CACHED_XMEM_ALLOC_HOOK.store(0, Ordering::Relaxed);
    CACHED_XMEM_FREE_HOOK.store(0, Ordering::Relaxed);
    CACHED_XMEM_HOOKS_BASE.store(main_base, Ordering::Release);
    (hooks_addr != 0).then_some(hooks_addr)
}

/// Résout dynamiquement `AllocHook` (`slot = 0`) ou `FreeHook` (`slot = 1`) depuis l'export
/// `__XMemAllocationHooks__` (`{ AllocHook, FreeHook }`) du module PE principal. Sur console,
/// `XMemAlloc`/`XMemFree` délèguent à ces hooks tandis que `XMemAllocDefault`/`XMemFreeDefault`
/// les court-circuitent toujours pour permettre aux hooks de déléguer sans récursion infinie.
fn lookup_xmem_hook(slot: usize) -> Option<usize> {
    let hooks_addr = lookup_xmem_hooks_addr()?;
    let ptr_addr = hooks_addr.checked_add(slot.checked_mul(size_of::<usize>())?)?;
    // SAFETY: `hooks_addr` provient de la table d'exports du module principal chargé en mémoire.
    let hook_fn = unsafe { ptr::read_unaligned(ptr_addr as *const usize) };
    if hook_fn == 0 {
        return None;
    }
    let cache = if slot == 0 {
        &CACHED_XMEM_ALLOC_HOOK
    } else {
        &CACHED_XMEM_FREE_HOOK
    };
    if cache.load(Ordering::Relaxed) == hook_fn {
        return Some(hook_fn);
    }
    if module_manager().find_by_address(hook_fn).is_some() {
        cache.store(hook_fn, Ordering::Relaxed);
        Some(hook_fn)
    } else {
        None
    }
}

fn xmem_alloc_default_impl(size: usize, attributes: u64) -> *mut c_void {
    let low = attributes as u32;
    let is_physical = (low & (1 << 31)) != 0;
    let zero = (low & (1 << 14)) != 0;
    let align_code = (low >> 15) & 0xF;
    let alignment = match (is_physical, align_code) {
        (true, 5) => 65536,
        (true, 6) => 2 * 1024 * 1024,
        (true, _) => 4096,
        (false, _) => 4096,
    };
    let ptr = unified_mem()
        .alloc(size, alignment, zero)
        .map(|p| p.cast::<c_void>())
        .unwrap_or_else(ptr::null_mut);
    sb_trace!(
        "xmem",
        "XMemAllocDefault(size={size}, align={alignment}, phys={is_physical}) -> {ptr:p}"
    );
    ptr
}

extern "win64" fn XMemAllocDefault(size: usize, attributes: u64) -> *mut c_void {
    ffi_guard!(CHANNEL, "XMemAllocDefault", ptr::null_mut(), {
        xmem_alloc_default_impl(size, attributes)
    })
}

extern "win64" fn XMemAlloc(size: usize, attributes: u64) -> *mut c_void {
    ffi_guard!(CHANNEL, "XMemAlloc", ptr::null_mut(), {
        if let Some(alloc_hook) = lookup_xmem_hook(0) {
            // SAFETY: `alloc_hook` est le dispatcher d'alloc du titre (`extern "win64"`), renseigné
            // par son propre code via `__XMemAllocationHooks__` dans un module PE chargé.
            let hook: extern "win64" fn(usize, u64) -> *mut c_void =
                unsafe { core::mem::transmute(alloc_hook) };
            let p = hook(size, attributes);
            sb_trace!(
                "xmem",
                "XMemAlloc(size={size}, flags={attributes:#x}) -> hook {p:p}"
            );
            return p;
        }
        xmem_alloc_default_impl(size, attributes)
    })
}

extern "win64" fn XMemFreeDefault(addr: *mut c_void, _attributes: u64) {
    ffi_guard!(CHANNEL, "XMemFreeDefault", (), {
        // SAFETY: contrat ABI `XMemFreeDefault`.
        let _ = unsafe { unified_mem().free(addr.cast::<u8>()) };
    });
}

extern "win64" fn XMemFree(addr: *mut c_void, attributes: u64) {
    ffi_guard!(CHANNEL, "XMemFree", (), {
        if let Some(free_hook) = lookup_xmem_hook(1) {
            // SAFETY: `free_hook` est le dispatcher de libération du titre (`extern "win64"`),
            // renseigné via `__XMemAllocationHooks__` dans un module PE chargé.
            let hook: extern "win64" fn(*mut c_void, u64) =
                unsafe { core::mem::transmute(free_hook) };
            hook(addr, attributes);
            return;
        }
        // SAFETY: contrat ABI `XMemFree`.
        let _ = unsafe { unified_mem().free(addr.cast::<u8>()) };
    });
}

extern "win64" fn XMemSize(addr: *const c_void, _attributes: u64) -> usize {
    ffi_guard!(CHANNEL, "XMemSize", 0, {
        unified_mem().size_of(addr.cast::<u8>())
    })
}

// ---------- xgameruntime.dll (GameOS Series X) ----------

extern "win64" fn XGameRuntimeInitialize() -> HResult {
    sb_info!(
        CHANNEL,
        "XGameRuntimeInitialize() -> S_OK (device=XboxSeriesX, gamertag='{}')",
        local_profile().gamertag
    );
    S_OK
}

extern "win64" fn XGameRuntimeUninitialize() {
    sb_debug!(CHANNEL, "XGameRuntimeUninitialize()");
}

extern "win64" fn XSystemGetDeviceType() -> u32 {
    sb_debug!(
        CHANNEL,
        "XSystemGetDeviceType() -> XboxScarlettAnaconda (Series X)"
    );
    XSYSTEM_DEVICE_XBOX_SERIES_X
}

extern "win64" fn XUserGetId(_user: usize, out_xuid: *mut u64) -> HResult {
    if out_xuid.is_null() {
        return E_POINTER;
    }
    // SAFETY: `out_xuid` vérifié non-nul.
    unsafe {
        *out_xuid = local_profile().xuid;
    }
    S_OK
}

extern "win64" fn XUserGetGamertag(
    _user: usize,
    _component: u32,
    buf_size: usize,
    buf: *mut u8,
    out_used: *mut usize,
) -> HResult {
    let tag = local_profile().gamertag.as_bytes();
    let needed = tag.len() + 1;
    if !out_used.is_null() {
        // SAFETY: `out_used` vérifié non-nul.
        unsafe {
            *out_used = needed;
        }
    }
    if !buf.is_null() && buf_size >= needed {
        // SAFETY: `buf` dispose d'au moins `needed` octets.
        unsafe {
            ptr::copy_nonoverlapping(tag.as_ptr(), buf, tag.len());
            *buf.add(tag.len()) = 0;
        }
    }
    S_OK
}

// ---------- XUser*, XPersistentLocalStorage* & XTaskQueue* multi-threadé ----------

#[repr(C)]
pub struct XAsyncBlock {
    pub queue: usize,
    pub context: *mut c_void,
    pub callback: Option<unsafe extern "win64" fn(*mut XAsyncBlock)>,
    pub internal: [u8; 32],
}

#[repr(C)]
pub struct XPersistentLocalStorageSpaceInfo {
    pub available_free_bytes: u64,
    pub total_free_bytes: u64,
    pub used_bytes: u64,
    pub total_bytes: u64,
}

struct TaskItem {
    context: usize,
    callback: usize,
    due: Instant,
}

struct TaskPort {
    mode: u32, // 0=ThreadPool, 1=SerializedThreadPool, 2=Manual, 3=Immediate
    items: Mutex<VecDeque<TaskItem>>,
    cv: Condvar,
}

struct TaskQueueObj {
    work: Arc<TaskPort>,
    completion: Arc<TaskPort>,
    terminated: Arc<AtomicBool>,
}

static NEXT_TQ_HANDLE: AtomicUsize = AtomicUsize::new(0x5000_0001);
static TASK_QUEUES: LazyLock<RwLock<HashMap<usize, Arc<TaskQueueObj>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));
static PROCESS_TASK_QUEUE: OnceLock<usize> = OnceLock::new();

fn spawn_task_port_worker(port: Arc<TaskPort>, terminated: Arc<AtomicBool>) {
    let _ = std::thread::Builder::new()
        .name("sb-xtaskqueue".to_string())
        .spawn(move || {
            let _ = init_thread_teb(0);
            module_manager().attach_current_thread_tls();
            loop {
                let item = {
                    let mut q = port.items.lock();
                    loop {
                        if terminated.load(Ordering::Acquire) && q.is_empty() {
                            return;
                        }
                        if let Some(front) = q.front() {
                            let now = Instant::now();
                            if front.due <= now {
                                break q.pop_front();
                            }
                            let due = front.due;
                            port.cv.wait_until(&mut q, due);
                        } else {
                            port.cv.wait(&mut q);
                        }
                    }
                };
                if let Some(t) = item {
                    invoke_task_item(&t, false);
                }
            }
        });
}

fn invoke_task_item(item: &TaskItem, canceled: bool) {
    sb_trace!(
        CHANNEL,
        "XTaskQueue invoke cb={:#x} ctx={:#x} canceled={canceled}",
        item.callback,
        item.context
    );
    if item.callback != 0 {
        // SAFETY: `XTaskQueueCallback` = `void CALLBACK(void* context, bool canceled)`.
        let cb: unsafe extern "win64" fn(*mut c_void, u8) =
            unsafe { core::mem::transmute(item.callback) };
        unsafe {
            cb(item.context as *mut c_void, u8::from(canceled));
        }
    }
}

/// Vrai si `handle` désigne une file `XTaskQueue` encore ouverte (helper pour `gdk_classes`).
pub(crate) fn task_queue_exists(handle: usize) -> bool {
    TASK_QUEUES.read().contains_key(&handle)
}

extern "win64" fn XUserAddAsync(_options: u32, async_block: *mut XAsyncBlock) -> HResult {
    if !async_block.is_null() {
        // SAFETY: `async_block` vérifié non-nul.
        let ab = unsafe { &mut *async_block };
        ab.internal[0] = 1; // terminé
        if let Some(cb) = ab.callback {
            // SAFETY: callback asynchrone Win64.
            unsafe {
                cb(async_block);
            }
        }
    }
    S_OK
}

extern "win64" fn XUserAddResult(_async_block: *mut XAsyncBlock, out_user: *mut usize) -> HResult {
    if out_user.is_null() {
        return E_POINTER;
    }
    // SAFETY: `out_user` vérifié non-nul.
    unsafe {
        *out_user = 1; // Handle profil local offline
    }
    S_OK
}

extern "win64" fn XUserCloseHandle(_user: usize) {}

extern "win64" fn XUserGetState(_user: usize, out_state: *mut u32) -> HResult {
    if out_state.is_null() {
        return E_POINTER;
    }
    // SAFETY: `out_state` vérifié non-nul (`XUserState::SignedIn = 0`).
    unsafe {
        *out_state = 0;
    }
    S_OK
}

pub(crate) extern "win64" fn XPersistentLocalStorageGetPathSize(out_size: *mut usize) -> HResult {
    if out_size.is_null() {
        return E_POINTER;
    }
    // `"S:\\\0"` = 4 octets
    // SAFETY: `out_size` vérifié non-nul.
    unsafe {
        *out_size = 4;
    }
    S_OK
}

pub(crate) extern "win64" fn XPersistentLocalStorageGetPath(
    path_size: usize,
    out_path: *mut u8,
    out_used: *mut usize,
) -> HResult {
    let virtual_root = b"S:\\\0";
    if !out_used.is_null() {
        // SAFETY: `out_used` vérifié non-nul.
        unsafe {
            *out_used = virtual_root.len();
        }
    }
    if out_path.is_null() || path_size < virtual_root.len() {
        return E_INVALIDARG;
    }
    // SAFETY: `out_path` dispose d'au moins 4 octets (jamais `/home`).
    unsafe {
        ptr::copy_nonoverlapping(virtual_root.as_ptr(), out_path, virtual_root.len());
    }
    S_OK
}

pub(crate) extern "win64" fn XPersistentLocalStorageGetSpaceInfo(
    out_info: *mut XPersistentLocalStorageSpaceInfo,
) -> HResult {
    if out_info.is_null() {
        return E_POINTER;
    }
    let total = 2u64 * 1024 * 1024 * 1024; // 2 Gio virtuel
    // SAFETY: `out_info` vérifié non-nul.
    unsafe {
        *out_info = XPersistentLocalStorageSpaceInfo {
            available_free_bytes: total,
            total_free_bytes: total,
            used_bytes: 0,
            total_bytes: total,
        };
    }
    S_OK
}

pub(crate) extern "win64" fn XTaskQueueCreate(
    work_mode: u32,
    completion_mode: u32,
    out_queue: *mut usize,
) -> HResult {
    ffi_guard!(CHANNEL, "XTaskQueueCreate", E_POINTER, {
        if out_queue.is_null() {
            return E_POINTER;
        }
        let work = Arc::new(TaskPort {
            mode: work_mode,
            items: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
        });
        let completion = Arc::new(TaskPort {
            mode: completion_mode,
            items: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
        });
        let terminated = Arc::new(AtomicBool::new(false));
        if work_mode == 0 || work_mode == 1 {
            spawn_task_port_worker(Arc::clone(&work), Arc::clone(&terminated));
        }
        if completion_mode == 0 || completion_mode == 1 {
            spawn_task_port_worker(Arc::clone(&completion), Arc::clone(&terminated));
        }
        let handle = NEXT_TQ_HANDLE.fetch_add(1, Ordering::AcqRel);
        TASK_QUEUES.write().insert(
            handle,
            Arc::new(TaskQueueObj {
                work,
                completion,
                terminated,
            }),
        );
        // SAFETY: `out_queue` vérifié non-nul.
        unsafe {
            *out_queue = handle;
        }
        sb_debug!(
            CHANNEL,
            "XTaskQueueCreate(work={work_mode}, comp={completion_mode}) -> {handle:#x}"
        );
        S_OK
    })
}

pub(crate) extern "win64" fn XTaskQueueGetCurrentProcessTaskQueue(
    out_queue: *mut usize,
) -> WinBool {
    if out_queue.is_null() {
        return WIN_FALSE;
    }
    let q = *PROCESS_TASK_QUEUE.get_or_init(|| {
        let mut h = 0usize;
        let _ = XTaskQueueCreate(0, 0, &mut h);
        h
    });
    // SAFETY: `out_queue` non-nul.
    unsafe {
        *out_queue = q;
    }
    WIN_TRUE
}

pub(crate) extern "win64" fn XTaskQueueSubmitDelayedCallback(
    queue: usize,
    port_kind: u32, // 0=Work, 1=Completion
    delay_ms: u32,
    context: *mut c_void,
    callback: usize,
) -> HResult {
    ffi_guard!(CHANNEL, "XTaskQueueSubmitDelayedCallback", E_INVALIDARG, {
        let Some(tq) = TASK_QUEUES.read().get(&queue).cloned() else {
            return E_INVALIDARG;
        };
        if tq.terminated.load(Ordering::Acquire) {
            return E_INVALIDARG;
        }
        let port = if port_kind == 1 {
            &tq.completion
        } else {
            &tq.work
        };
        sb_trace!(
            CHANNEL,
            "XTaskQueueSubmitDelayed(q={queue:#x}, port={port_kind}, delay={delay_ms}ms, cb={callback:#x}, ctx={ctx:#x})",
            ctx = context as usize
        );
        let item = TaskItem {
            context: context as usize,
            callback,
            due: Instant::now() + Duration::from_millis(u64::from(delay_ms)),
        };
        if port.mode == 3 && delay_ms == 0 {
            // Immediate
            invoke_task_item(&item, false);
            return S_OK;
        }
        port.items.lock().push_back(item);
        port.cv.notify_one();
        S_OK
    })
}

extern "win64" fn XTaskQueueSubmitCallback(
    queue: usize,
    port_kind: u32,
    context: *mut c_void,
    callback: usize,
) -> HResult {
    XTaskQueueSubmitDelayedCallback(queue, port_kind, 0, context, callback)
}

pub(crate) extern "win64" fn XTaskQueueDispatch(
    queue: usize,
    port_kind: u32,
    timeout_ms: u32,
) -> WinBool {
    ffi_guard!(CHANNEL, "XTaskQueueDispatch", WIN_FALSE, {
        let Some(tq) = TASK_QUEUES.read().get(&queue).cloned() else {
            return WIN_FALSE;
        };
        let port = if port_kind == 1 {
            &tq.completion
        } else {
            &tq.work
        };
        let deadline = if timeout_ms == u32::MAX {
            None
        } else {
            Some(Instant::now() + Duration::from_millis(u64::from(timeout_ms)))
        };
        let item = {
            let mut q = port.items.lock();
            loop {
                if let Some(front) = q.front()
                    && front.due <= Instant::now()
                {
                    break q.pop_front();
                }
                if let Some(dl) = deadline {
                    if Instant::now() >= dl {
                        break None;
                    }
                    port.cv.wait_until(&mut q, dl);
                } else {
                    port.cv.wait(&mut q);
                }
            }
        };
        if let Some(t) = item {
            invoke_task_item(&t, false);
            WIN_TRUE
        } else {
            WIN_FALSE
        }
    })
}

pub(crate) extern "win64" fn XTaskQueueTerminate(
    queue: usize,
    _wait: WinBool,
    _context: *mut c_void,
    _callback: usize,
) -> HResult {
    if let Some(tq) = TASK_QUEUES.read().get(&queue).cloned() {
        tq.terminated.store(true, Ordering::Release);
        tq.work.cv.notify_all();
        tq.completion.cv.notify_all();
    }
    S_OK
}

pub(crate) extern "win64" fn XTaskQueueCloseHandle(queue: usize) {
    let _ = XTaskQueueTerminate(queue, WIN_FALSE, ptr::null_mut(), 0);
    TASK_QUEUES.write().remove(&queue);
}

extern "win64" fn XAsyncGetStatus(_async_block: *mut XAsyncBlock, _wait: WinBool) -> HResult {
    S_OK
}

extern "win64" fn XAsyncGetResultSize(
    _async_block: *mut XAsyncBlock,
    out_size: *mut usize,
) -> HResult {
    if !out_size.is_null() {
        // SAFETY: non-nul.
        unsafe {
            *out_size = 0;
        }
    }
    S_OK
}

// ---------- Réseau offline strict (XCurl / libHttpClient.GDK) ----------

extern "win64" fn HCInitialize(_args: *mut c_void) -> HResult {
    sb_info!("network", "HCInitialize() -> S_OK (mode offline strict)");
    S_OK
}

extern "win64" fn HCCleanup() {}

extern "win64" fn HCGlobalGetLibVersion(out_ver: *mut *const i8) -> HResult {
    if !out_ver.is_null() {
        // SAFETY: chaîne C statique.
        unsafe {
            *out_ver = c"1.0.0-scarletbridge-offline".as_ptr();
        }
    }
    S_OK
}

extern "win64" fn HCHttpCallCreate(out_call: *mut usize) -> HResult {
    sb_stub!(
        "network",
        "HCHttpCallCreate",
        "bloqué par mode offline strict (SB_OFFLINE_MODE=1)"
    );
    if !out_call.is_null() {
        // SAFETY: `out_call` vérifié non-nul.
        unsafe {
            *out_call = 0;
        }
    }
    E_NOTIMPL
}

extern "win64" fn HCHttpCallCloseHandle(_call: usize) -> HResult {
    S_OK
}

extern "win64" fn HCHttpCallPerformAsync(_call: usize, _async_block: *mut c_void) -> HResult {
    E_NOTIMPL
}

extern "win64" fn curl_global_init(_flags: i64) -> i32 {
    0 // CURLE_OK
}

extern "win64" fn curl_global_cleanup() {}

extern "win64" fn curl_easy_init() -> *mut c_void {
    sb_debug!(
        "network",
        "curl_easy_init() -> handle offline factice (toute requête renverra CURLE_COULDNT_CONNECT)"
    );
    Box::into_raw(Box::new(0xC001_0FF1u64)).cast()
}

extern "win64" fn curl_easy_setopt(_handle: *mut c_void, _opt: i32, _val: usize) -> i32 {
    0 // CURLE_OK
}

extern "win64" fn curl_easy_perform(_handle: *mut c_void) -> i32 {
    sb_stub!(
        "network",
        "curl_easy_perform",
        "bloqué par mode offline strict -> CURLE_COULDNT_CONNECT (7)"
    );
    7 // CURLE_COULDNT_CONNECT
}

extern "win64" fn curl_easy_cleanup(handle: *mut c_void) {
    if !handle.is_null() {
        // SAFETY: alloué dans `curl_easy_init`.
        unsafe {
            let _ = Box::from_raw(handle.cast::<u64>());
        }
    }
}

extern "win64" fn curl_easy_getinfo(_handle: *mut c_void, _info: i32, _out: *mut c_void) -> i32 {
    0
}

extern "win64" fn curl_slist_append(list: *mut c_void, _s: *const i8) -> *mut c_void {
    list
}

extern "win64" fn curl_slist_free_all(_list: *mut c_void) {}

extern "win64" fn curl_multi_init() -> *mut c_void {
    Box::into_raw(Box::new(0xC002_0FF1u64)).cast()
}

extern "win64" fn curl_multi_cleanup(handle: *mut c_void) -> i32 {
    if !handle.is_null() {
        // SAFETY: alloué dans `curl_multi_init`.
        unsafe {
            let _ = Box::from_raw(handle.cast::<u64>());
        }
    }
    0
}

// ---------- GameInput.dll → SDL3 (manettes Xbox + vibrations) ----------
//
// L'interface `IGameInput` suit l'en-tête public `GameInput.h` (Windows SDK 10.0.26100) :
// après `IUnknown` (slots 0..2), les méthodes sont, dans l'ordre :
//   3  GetCurrentTimestamp       4  GetCurrentReading         5  GetNextReading
//   6  GetPreviousReading        7  GetTemporalReading        8  RegisterReadingCallback
//   9  RegisterDeviceCallback   10  RegisterSystemButtonCallback
//  11  RegisterKeyboardLayoutCallback
//  12  StopCallback             13  UnregisterCallback       14  CreateDispatcher
//  15  CreateAggregateDevice    16  FindDeviceFromId         17  FindDeviceFromObject
//  18  FindDeviceFromPlatformHandle  19  FindDeviceFromPlatformString
//  20  EnableOemDeviceSupport   21  SetFocusPolicy
// `IGameInputReading` (slots 0..24) expose `GetInputKind` (3), `GetSequenceNumber` (4),
// `GetTimestamp` (5), `GetDevice` (6), puis les getters d'état, dont `GetGamepadState` (22).
// `IGameInputDispatcher` (slots 0..4) expose `Dispatch` (3) et `OpenWaitHandle` (4).

/// `GameInputKindGamepad` (valeur de l'enum public `GameInputKind`).
const GAMEINPUT_KIND_GAMEPAD: u32 = 0x0004_0000;
/// `GameInputKindKeyboard` (valeur de l'enum public `GameInputKind`).
const GAMEINPUT_KIND_KEYBOARD: u32 = 0x0000_0010;
/// `GameInputDeviceStatus::Connected`.
const GAMEINPUT_DEVICE_CONNECTED: u32 = 0x0000_0001;
/// `GameInputDeviceStatus::InputEnabled`.
const GAMEINPUT_DEVICE_INPUT_ENABLED: u32 = 0x0000_0002;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct GameInputGamepadState {
    pub buttons: u32,
    pub left_trigger: f32,
    pub right_trigger: f32,
    pub left_thumbstick_x: f32,
    pub left_thumbstick_y: f32,
    pub right_thumbstick_x: f32,
    pub right_thumbstick_y: f32,
}

/// `GameInputGamepadState` doit refléter exactement la disposition ABI `GameInput.h`.
const _: () = {
    assert!(size_of::<GameInputGamepadState>() == 28);
    assert!(core::mem::offset_of!(GameInputGamepadState, right_thumbstick_y) == 24);
};

/// Horodatage courant en microsecondes (base Unix), cohérent entre `GetCurrentTimestamp`
/// et les lectures produites par le HLE.
fn gi_now_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

#[repr(C)]
struct GameInputReadingVtbl {
    slots: [VtblSlot; 25],
}

#[repr(C)]
struct GameInputReadingObject {
    header: ComHeader,
    kind: u32,
    state: GameInputGamepadState,
    keys: Vec<GameInputKeyState>,
    sequence: u64,
    timestamp: u64,
}

/// `GameInputKeyState` (12 octets, `GameInput.h`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct GameInputKeyState {
    scan_code: u32,
    code_point: u32,
    virtual_key: u8,
    is_dead_key: bool,
}

impl From<KeySnapshot> for GameInputKeyState {
    fn from(k: KeySnapshot) -> Self {
        Self {
            scan_code: k.scan_code,
            code_point: k.code_point,
            virtual_key: k.virtual_key,
            is_dead_key: false,
        }
    }
}

extern "win64" fn gi_noop() -> HResult {
    S_OK
}

extern "win64" fn gi_reading_qi(
    this: *mut ComHeader,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> HResult {
    com_query_interface_list("IGameInputReading", this, riid, ppv, &[])
}

extern "win64" fn gi_reading_get_kind(this: *mut GameInputReadingObject) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` valide.
    unsafe { (*this).kind }
}

extern "win64" fn gi_reading_get_sequence(
    this: *mut GameInputReadingObject,
    _input_kind: u32,
) -> u64 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` valide.
    unsafe { (*this).sequence }
}

extern "win64" fn gi_reading_get_timestamp(this: *mut GameInputReadingObject) -> u64 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` valide.
    unsafe { (*this).timestamp }
}

extern "win64" fn gi_reading_get_device(
    this: *mut GameInputReadingObject,
    out_device: *mut *mut c_void,
) {
    if !out_device.is_null() {
        let keyboard = !this.is_null() && {
            // SAFETY: `this` valide.
            unsafe { (*this).kind & GAMEINPUT_KIND_KEYBOARD != 0 }
        };
        // SAFETY: `out_device` non-nul ; pointe vers le device « agrégé » partagé du HLE.
        unsafe {
            *out_device = if keyboard {
                shared_keyboard_device()
            } else {
                shared_gameinput_device()
            };
        }
    }
}

extern "win64" fn gi_reading_get_key_count(this: *mut GameInputReadingObject) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` valide.
    unsafe { (*this).keys.len() as u32 }
}

extern "win64" fn gi_reading_get_key_state(
    this: *mut GameInputReadingObject,
    count: u32,
    out_state: *mut GameInputKeyState,
) -> u32 {
    if this.is_null() || out_state.is_null() {
        return 0;
    }
    // SAFETY: `this` valide ; le titre fournit `count` entrées dans `out_state`.
    unsafe {
        let keys = &(*this).keys;
        let n = keys.len().min(count as usize);
        if n != 0 {
            static SEEN: AtomicU64 = AtomicU64::new(0);
            if SEEN.fetch_add(1, Ordering::Relaxed).is_multiple_of(1000) {
                sb_debug!(
                    "gameinput",
                    "GetKeyState(count={count}) -> {n} touche(s), vk={:#x} scan={:#x}",
                    keys[0].virtual_key,
                    keys[0].scan_code
                );
            }
        }
        ptr::copy_nonoverlapping(keys.as_ptr(), out_state, n);
        n as u32
    }
}

extern "win64" fn gi_reading_get_gamepad_state(
    this: *mut GameInputReadingObject,
    out_state: *mut GameInputGamepadState,
) -> i32 {
    if this.is_null() || out_state.is_null() {
        return 0;
    }
    // SAFETY: `this` et `out_state` vérifiés non-nuls.
    unsafe {
        *out_state = (*this).state;
    }
    1
}

const fn build_gi_reading_vtbl() -> GameInputReadingVtbl {
    // `gi_noop` renvoie 0 : correct pour tous les getters « renvoie 0 / false ».
    let mut slots = [vslot(gi_noop as *const c_void); 25];
    slots[0] = vslot(gi_reading_qi as *const c_void);
    slots[1] = vslot(com_add_ref as *const c_void);
    slots[2] = vslot(com_release as *const c_void);
    slots[3] = vslot(gi_reading_get_kind as *const c_void); // GetInputKind
    slots[4] = vslot(gi_reading_get_sequence as *const c_void); // GetSequenceNumber (u64 → 0)
    slots[5] = vslot(gi_reading_get_timestamp as *const c_void); // GetTimestamp
    slots[6] = vslot(gi_reading_get_device as *const c_void); // GetDevice
    // slots 7..13 : GetRawReport / états controller et switch → gi_noop.
    slots[14] = vslot(gi_reading_get_key_count as *const c_void); // GetKeyCount
    slots[15] = vslot(gi_reading_get_key_state as *const c_void); // GetKeyState
    // slots 16..21 : mouse / touch / motion / arcade / flight → gi_noop (0 / false)
    slots[22] = vslot(gi_reading_get_gamepad_state as *const c_void); // GetGamepadState
    // slots 23..24 : GetRacingWheelState / GetUiNavigationState → gi_noop (false)
    GameInputReadingVtbl { slots }
}

static GI_READING_VTBL: GameInputReadingVtbl = build_gi_reading_vtbl();

/// Construit une lecture de manette fraîche à partir de l'état SDL3 courant et la « fuit »
/// volontairement (le titre en devient propriétaire ; `Release` est un no-op dans le HLE,
/// voir [`ComHeader::release`]). Utilisé par les tests et les lectures ponctuelles.
fn gi_poll_reading() -> *mut c_void {
    gi_build_reading(
        Sdl3Lib::load()
            .map(|s| s.poll_primary_gamepad())
            .unwrap_or_default(),
    )
}

fn gi_auto_press_a_ms() -> Option<u64> {
    static MS: OnceLock<Option<u64>> = OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("SB_AUTO_PRESS_A_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
    })
}

fn gamepad_state_of(snap: GamepadSnapshot) -> GameInputGamepadState {
    GameInputGamepadState {
        buttons: snap.buttons_mask,
        left_trigger: snap.left_trigger as f32,
        right_trigger: snap.right_trigger as f32,
        left_thumbstick_x: snap.left_thumb_x as f32,
        left_thumbstick_y: snap.left_thumb_y as f32,
        right_thumbstick_x: snap.right_thumb_x as f32,
        right_thumbstick_y: snap.right_thumb_y as f32,
    }
}

/// Lecture courante pour le type demandé, mise à jour en place : le titre sonde
/// des centaines de milliers de fois par seconde, allouer à chaque appel ferait
/// exploser la mémoire.
fn gi_poll_reading_kind(input_kind: u32) -> *mut c_void {
    static GAMEPAD: OnceLock<usize> = OnceLock::new();
    static KEYBOARD: OnceLock<usize> = OnceLock::new();
    static UPDATE: Mutex<()> = Mutex::new(());

    let keyboard =
        input_kind & GAMEINPUT_KIND_KEYBOARD != 0 && input_kind & GAMEINPUT_KIND_GAMEPAD == 0;
    {
        static SEEN: AtomicU64 = AtomicU64::new(0);
        let bit: u64 = if keyboard { 2 } else { 1 };
        let before = SEEN.fetch_or(bit, Ordering::Relaxed);
        if before & bit == 0 {
            sb_debug!(
                "gameinput",
                "première lecture demandée : kind={input_kind:#x} (clavier={keyboard})"
            );
        }
    }
    let cell = if keyboard { &KEYBOARD } else { &GAMEPAD };
    let addr = *cell.get_or_init(|| {
        let kind = if keyboard {
            GAMEINPUT_KIND_KEYBOARD | GAMEINPUT_KIND_GAMEPAD
        } else {
            GAMEINPUT_KIND_GAMEPAD
        };
        Box::into_raw(Box::new(GameInputReadingObject {
            header: ComHeader::new((&raw const GI_READING_VTBL).cast()),
            kind,
            state: GameInputGamepadState::default(),
            keys: Vec::new(),
            sequence: 0,
            timestamp: 0,
        })) as usize
    });
    let _guard = UPDATE.lock();
    // SAFETY: objet alloué ci-dessus, jamais libéré, et les mises à jour sont
    // sérialisées par `UPDATE`.
    let reading = unsafe { &mut *(addr as *mut GameInputReadingObject) };
    reading.sequence = reading.sequence.wrapping_add(1);
    reading.timestamp = gi_now_us();
    let sdl = Sdl3Lib::load();
    if keyboard {
        reading.keys = sdl
            .map(|s| s.pressed_keys())
            .unwrap_or_default()
            .into_iter()
            .map(GameInputKeyState::from)
            .collect();
        // Le titre interroge la lecture clavier mais son UI peut lire aussi
        // `GetGamepadState` (Entrée y est mappée sur A).
        reading.state = gamepad_state_of(sdl.map(|s| s.poll_primary_gamepad()).unwrap_or_default());
        // Fronts clavier → messages Win32 (WM_KEYDOWN/UP), au cas où l'UI du
        // titre pompe `PeekMessageA` au lieu de GameInput.
        let current: HashMap<u32, u8> = reading
            .keys
            .iter()
            .map(|k| (k.scan_code, k.virtual_key))
            .collect();
        {
            let mut last = GI_LAST_KEYS.lock();
            for (&scan, &vk) in current.iter() {
                if !last.contains_key(&scan) {
                    crate::kernel_ext::post_guest_key_event(vk, scan, true);
                }
            }
            for (&scan, &vk) in last.iter() {
                if !current.contains_key(&scan) {
                    crate::kernel_ext::post_guest_key_event(vk, scan, false);
                }
            }
            *last = current;
        }
        if let Some(k) = reading.keys.first() {
            static N: AtomicU64 = AtomicU64::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed) + 1;
            if n == 1 || n.is_multiple_of(300) {
                sb_debug!(
                    "gameinput",
                    "lecture clavier : {} touche(s), 1re vk={:#x} scan={:#x}",
                    reading.keys.len(),
                    k.virtual_key,
                    k.scan_code
                );
            }
        }
    } else {
        reading.state = gamepad_state_of(sdl.map(|s| s.poll_primary_gamepad()).unwrap_or_default());
        if let Some(ms) = gi_auto_press_a_ms() {
            let start = ms.saturating_mul(1000);
            let now = gi_now_us();
            if now >= start && now < start.saturating_add(250_000) {
                reading.state.buttons |= 0x0004;
            }
        }
        reading.keys.clear();
    }
    addr as *mut c_void
}

/// Construit une `IGameInputReading` (Box allouée, jamais libérée) depuis un instantané.
fn gi_build_reading(snap: GamepadSnapshot) -> *mut c_void {
    static SEQUENCE: AtomicU64 = AtomicU64::new(1);
    let reading = Box::new(GameInputReadingObject {
        header: ComHeader::new((&raw const GI_READING_VTBL).cast()),
        kind: GAMEINPUT_KIND_GAMEPAD,
        state: gamepad_state_of(snap),
        keys: Vec::new(),
        sequence: SEQUENCE.fetch_add(1, Ordering::Relaxed),
        timestamp: gi_now_us(),
    });
    Box::into_raw(reading).cast()
}

#[repr(C)]
struct GameInputVtbl {
    slots: [VtblSlot; 22],
}

#[repr(C)]
struct GameInputObject {
    header: ComHeader,
}

extern "win64" fn gi_qi(this: *mut ComHeader, riid: *const Guid, ppv: *mut *mut c_void) -> HResult {
    com_query_interface_list("IGameInput", this, riid, ppv, &[])
}

extern "win64" fn gi_get_current_timestamp(_this: *mut GameInputObject) -> u64 {
    gi_now_us()
}

extern "win64" fn gi_get_current_reading(
    _this: *mut GameInputObject,
    input_kind: u32,
    _device: *mut c_void,
    out_reading: *mut *mut c_void,
) -> HResult {
    if out_reading.is_null() {
        return E_POINTER;
    }
    // Diagnostic : le titre sonde-t-il l'entrée ? (état du pad SDL3)
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed) + 1;
    let snap = Sdl3Lib::load()
        .map(|s| s.poll_primary_gamepad())
        .unwrap_or_default();
    if n == 1 || (snap.buttons_mask != 0 && n.is_multiple_of(1000)) {
        sb_debug!(
            "gameinput",
            "GetCurrentReading #{n} -> connected={} buttons={:#x} lt={:.2} rt={:.2}",
            snap.connected,
            snap.buttons_mask,
            snap.left_trigger,
            snap.right_trigger
        );
    }
    // SAFETY: `out_reading` vérifié non-nul.
    unsafe {
        *out_reading = gi_poll_reading_kind(input_kind);
    }
    S_OK
}

/// `GAMEINPUT_E_READING_NOT_FOUND` (0x838A0007) : aucune lecture plus récente/ancienne.
const GAMEINPUT_E_READING_NOT_FOUND: HResult = 0x838A_0007_u32 as i32;

/// `GetNextReading` : sans file historique de lectures, aucune lecture n'est plus récente
/// que `reference` (renvoyer `S_OK` en boucle bloquerait les `while (SUCCEEDED(GetNextReading))`).
extern "win64" fn gi_get_next_reading(
    _this: *mut GameInputObject,
    _reference: *mut c_void,
    _input_kind: u32,
    _device: *mut c_void,
    out_reading: *mut *mut c_void,
) -> HResult {
    if !out_reading.is_null() {
        // SAFETY: `out_reading` vérifié non-nul.
        unsafe {
            *out_reading = ptr::null_mut();
        }
    }
    GAMEINPUT_E_READING_NOT_FOUND
}

extern "win64" fn gi_get_previous_reading(
    _this: *mut GameInputObject,
    _reference: *mut c_void,
    _input_kind: u32,
    _device: *mut c_void,
    out_reading: *mut *mut c_void,
) -> HResult {
    if !out_reading.is_null() {
        // SAFETY: `out_reading` vérifié non-nul.
        unsafe {
            *out_reading = ptr::null_mut();
        }
    }
    GAMEINPUT_E_READING_NOT_FOUND
}

extern "win64" fn gi_get_temporal_reading(
    _this: *mut GameInputObject,
    _timestamp: u64,
    _device: *mut c_void,
    out_reading: *mut *mut c_void,
) -> HResult {
    if out_reading.is_null() {
        return E_POINTER;
    }
    // SAFETY: `out_reading` vérifié non-nul.
    unsafe {
        *out_reading = gi_poll_reading();
    }
    S_OK
}

// --- Callbacks de lecture + dispatcher ---

/// Entrée de registre d'un callback de lecture (fonction + contexte du titre).
struct GiReadingCallback {
    context: usize,
    callback: usize,
}

static GI_READING_CALLBACKS: LazyLock<Mutex<HashMap<u64, GiReadingCallback>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static GI_NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);
/// Dernier état clavier, pour poster les fronts down/up dans la file Win32.
static GI_LAST_KEYS: LazyLock<Mutex<HashMap<u32, u8>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Empreinte d'un état de manette (boutons + axes quantifiés sur 16 bits) pour ne notifier
/// les callbacks de lecture que lorsqu'une valeur change réellement, comme `Dispatch` natif.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct GiReadingFingerprint {
    buttons: u32,
    left_trigger: i16,
    right_trigger: i16,
    left_x: i16,
    left_y: i16,
    right_x: i16,
    right_y: i16,
}

impl GiReadingFingerprint {
    fn of(snap: &GamepadSnapshot) -> Self {
        let q = |v: f64| (v.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        Self {
            buttons: snap.buttons_mask,
            left_trigger: q(snap.left_trigger),
            right_trigger: q(snap.right_trigger),
            left_x: q(snap.left_thumb_x),
            left_y: q(snap.left_thumb_y),
            right_x: q(snap.right_thumb_x),
            right_y: q(snap.right_thumb_y),
        }
    }
}

static GI_LAST_DISPATCHED: Mutex<Option<GiReadingFingerprint>> = Mutex::new(None);

type GiReadingCallbackFn = unsafe extern "win64" fn(u64, *mut c_void, *mut c_void, u8);

extern "win64" fn gi_register_reading_callback(
    _this: *mut GameInputObject,
    _device: *mut c_void,
    _input_kind: u32,
    _analog_threshold: f32,
    context: *mut c_void,
    callback: usize,
    out_token: *mut u64,
) -> HResult {
    ffi_guard!("gameinput", "RegisterReadingCallback", E_INVALIDARG, {
        if callback == 0 {
            return E_INVALIDARG;
        }
        let token = GI_NEXT_TOKEN.fetch_add(1, Ordering::AcqRel);
        GI_READING_CALLBACKS.lock().insert(
            token,
            GiReadingCallback {
                context: context as usize,
                callback,
            },
        );
        if !out_token.is_null() {
            // SAFETY: `out_token` non-nul.
            unsafe { *out_token = token };
        }
        sb_debug!("gameinput", "RegisterReadingCallback() -> token {token}");
        S_OK
    })
}

type GiDeviceCallbackFn = unsafe extern "win64" fn(u64, *mut c_void, *mut c_void, u64, u32, u32);

/// Callback d'appareil : comme la console, l'énumération signale immédiatement
/// les appareils déjà présents (le titre ne sonde l'entrée qu'après cela).
extern "win64" fn gi_register_device_callback(
    _this: *mut GameInputObject,
    device: *mut c_void,
    input_kind: u32,
    status_filter: u32,
    enumeration_kind: u32,
    context: *mut c_void,
    callback: usize,
    out_token: *mut u64,
) -> HResult {
    ffi_guard!("gameinput", "RegisterDeviceCallback", E_INVALIDARG, {
        if callback == 0 {
            return E_INVALIDARG;
        }
        if !device.is_null() {
            // Filtrage par appareil : un seul appareil agrégé côté HLE.
            return S_OK;
        }
        let token = GI_NEXT_TOKEN.fetch_add(1, Ordering::AcqRel);
        if !out_token.is_null() {
            // SAFETY: `out_token` non-nul.
            unsafe { *out_token = token };
        }
        sb_info!(
            "gameinput",
            "RegisterDeviceCallback(kind={input_kind:#x}, filter={status_filter:#x}, enum={enumeration_kind}) -> token {token}"
        );
        if std::env::var("SB_GI_NO_DEVICE_CALLBACK").ok().as_deref() == Some("1") {
            return S_OK;
        }
        let status = gi_device_get_status(core::ptr::null_mut());
        let wants_gamepad =
            input_kind == 0 || input_kind & GAMEINPUT_KIND_GAMEPAD != 0 || input_kind == u32::MAX;
        let wants_keyboard =
            input_kind & GAMEINPUT_KIND_KEYBOARD != 0 && input_kind & GAMEINPUT_KIND_GAMEPAD == 0;
        let wants_connected = status_filter == 0
            || status_filter & (GAMEINPUT_DEVICE_CONNECTED | GAMEINPUT_DEVICE_INPUT_ENABLED) != 0;
        let keyboard_disabled =
            std::env::var("SB_GI_NO_KEYBOARD_DEVICE").ok().as_deref() == Some("1");
        if enumeration_kind != 0
            && (wants_gamepad || (wants_keyboard && !keyboard_disabled))
            && wants_connected
            && status & GAMEINPUT_DEVICE_CONNECTED != 0
        {
            let cb: GiDeviceCallbackFn = unsafe { core::mem::transmute(callback) };
            let keyboard_as_gamepad =
                std::env::var("SB_GI_KEYBOARD_AS_GAMEPAD").ok().as_deref() == Some("1");
            let dev = if wants_keyboard && !keyboard_as_gamepad {
                shared_keyboard_device()
            } else {
                shared_gameinput_device()
            };
            let ts = gi_now_us();
            // Le titre change de chemin de boot s'il voit une manette trop tôt
            // (frames noires, pas d'intro). On laisse donc le boot/vidéo démarrer
            // avant de livrer l'énumération ; la valeur est réglable.
            let delay_ms = std::env::var("SB_GI_DEVICE_DELAY_MS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(8000);
            sb_info!(
                "gameinput",
                "device callback {token:#x} : device connecté livré dans {delay_ms} ms (enum={enumeration_kind})"
            );
            let invoke = {
                let (ctx, dev_addr) = (context as usize, dev as usize);
                move || {
                    // SAFETY: pointeurs valides pour la durée du processus (device
                    // agrégé immortel, contexte fourni par le titre).
                    unsafe {
                        cb(
                            token,
                            ctx as *mut c_void,
                            dev_addr as *mut c_void,
                            ts,
                            GAMEINPUT_DEVICE_CONNECTED,
                            0,
                        )
                    };
                }
            };
            if delay_ms == 0 {
                invoke();
            } else {
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(delay_ms));
                    invoke();
                });
            }
        }
        S_OK
    })
}

extern "win64" fn gi_register_system_button_callback(
    _this: *mut GameInputObject,
    _device: *mut c_void,
    _button_filter: u32,
    _context: *mut c_void,
    _callback: usize,
    out_token: *mut u64,
) -> HResult {
    if !out_token.is_null() {
        // SAFETY: `out_token` non-nul.
        unsafe { *out_token = GI_NEXT_TOKEN.fetch_add(1, Ordering::AcqRel) };
    }
    S_OK
}

extern "win64" fn gi_register_keyboard_layout_callback(
    _this: *mut GameInputObject,
    _device: *mut c_void,
    _context: *mut c_void,
    _callback: usize,
    out_token: *mut u64,
) -> HResult {
    if !out_token.is_null() {
        // SAFETY: `out_token` non-nul.
        unsafe { *out_token = GI_NEXT_TOKEN.fetch_add(1, Ordering::AcqRel) };
    }
    S_OK
}

extern "win64" fn gi_stop_callback(_this: *mut GameInputObject, token: u64) {
    GI_READING_CALLBACKS.lock().remove(&token);
}

extern "win64" fn gi_unregister_callback(
    _this: *mut GameInputObject,
    token: u64,
    _timeout: u64,
) -> u8 {
    u8::from(GI_READING_CALLBACKS.lock().remove(&token).is_some())
}

#[repr(C)]
struct GameInputDispatcherVtbl {
    slots: [VtblSlot; 5],
}

#[repr(C)]
struct GameInputDispatcherObject {
    header: ComHeader,
}

extern "win64" fn gi_dispatcher_qi(
    this: *mut ComHeader,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> HResult {
    com_query_interface_list("IGameInputDispatcher", this, riid, ppv, &[])
}

/// Invoque chaque callback de lecture enregistré avec une lecture fraîche de la manette, mais
/// uniquement si l'état a changé depuis le dernier `Dispatch` (sémantique des callbacks natifs :
/// ils ne se déclenchent que sur une entrée nouvelle). Retourne `true` si au moins un callback
/// a été appelé.
fn gi_dispatch_readings() -> bool {
    let entries: Vec<(u64, usize, usize)> = {
        let reg = GI_READING_CALLBACKS.lock();
        reg.iter()
            .map(|(&t, e)| (t, e.context, e.callback))
            .collect()
    };
    if entries.is_empty() {
        return false;
    }
    let snap = Sdl3Lib::load()
        .map(|s| s.poll_primary_gamepad())
        .unwrap_or_default();
    let fingerprint = GiReadingFingerprint::of(&snap);
    {
        let mut last = GI_LAST_DISPATCHED.lock();
        if *last == Some(fingerprint) {
            return false;
        }
        *last = Some(fingerprint);
    }
    let reading = gi_build_reading(snap);
    for (token, context, callback) in entries {
        // SAFETY: `callback` est le pointeur de fonction `GameInputReadingCallback` fourni
        // par le titre (`extern "win64"`), résolu depuis son module PE.
        let f: GiReadingCallbackFn = unsafe { core::mem::transmute(callback) };
        // SAFETY: invocation ABI Win64 du callback du titre.
        unsafe {
            f(token, context as *mut c_void, reading, 0);
        }
    }
    true
}

extern "win64" fn gi_dispatcher_dispatch(_this: *mut GameInputDispatcherObject, _quota: u64) -> u8 {
    ffi_guard!("gameinput", "IGameInputDispatcher::Dispatch", 0, {
        u8::from(gi_dispatch_readings())
    })
}

extern "win64" fn gi_dispatcher_open_wait_handle(
    _this: *mut GameInputDispatcherObject,
    out_handle: *mut *mut c_void,
) -> HResult {
    if !out_handle.is_null() {
        // SAFETY: `out_handle` non-nul ; pas de handle d'attente dans le HLE.
        unsafe { *out_handle = ptr::null_mut() };
    }
    E_NOTIMPL
}

const fn build_gi_dispatcher_vtbl() -> GameInputDispatcherVtbl {
    GameInputDispatcherVtbl {
        slots: [
            vslot(gi_dispatcher_qi as *const c_void),
            vslot(com_add_ref as *const c_void),
            vslot(com_release as *const c_void),
            vslot(gi_dispatcher_dispatch as *const c_void), // Dispatch
            vslot(gi_dispatcher_open_wait_handle as *const c_void), // OpenWaitHandle
        ],
    }
}

static GI_DISPATCHER_VTBL: GameInputDispatcherVtbl = build_gi_dispatcher_vtbl();

extern "win64" fn gi_create_dispatcher(
    _this: *mut GameInputObject,
    out_dispatcher: *mut *mut c_void,
) -> HResult {
    ffi_guard!("gameinput", "CreateDispatcher", E_POINTER, {
        if out_dispatcher.is_null() {
            return E_POINTER;
        }
        let d = Box::new(GameInputDispatcherObject {
            header: ComHeader::new((&raw const GI_DISPATCHER_VTBL).cast()),
        });
        // SAFETY: `out_dispatcher` vérifié non-nul.
        unsafe { *out_dispatcher = Box::into_raw(d).cast() };
        S_OK
    })
}

// --- Device « agrégé » minimal ---

#[repr(C)]
struct GameInputDeviceVtbl {
    slots: [VtblSlot; 21],
}

#[repr(C)]
struct GameInputDeviceObject {
    header: ComHeader,
    keyboard: bool,
}

/// `GameInputUsage` / `GameInputVersion` (dispositions ABI `GameInput.h`).
#[repr(C)]
#[derive(Clone, Copy)]
struct GiUsage {
    page: u16,
    id: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GiVersion {
    major: u16,
    minor: u16,
    build: u16,
    revision: u16,
}

/// `GameInputDeviceInfo` (disposition ABI `GameInput.h`). Les champs pointeurs sont stockés en
/// `usize` (0 = NULL) pour que la structure reste constructible dans une `static` Sync.
#[repr(C)]
#[derive(Clone, Copy)]
struct GiDeviceInfo {
    info_size: u32,
    vendor_id: u16,
    product_id: u16,
    revision_number: u16,
    interface_number: u8,
    collection_number: u8,
    usage: GiUsage,
    hardware_version: GiVersion,
    firmware_version: GiVersion,
    device_id: [u8; 32],
    device_root_id: [u8; 32],
    device_family: i32,
    capabilities: u32,
    supported_input: u32,
    supported_rumble_motors: u32,
    input_report_count: u32,
    output_report_count: u32,
    feature_report_count: u32,
    controller_axis_count: u32,
    controller_button_count: u32,
    controller_switch_count: u32,
    touch_point_count: u32,
    touch_sensor_count: u32,
    force_feedback_motor_count: u32,
    haptic_feedback_motor_count: u32,
    device_string_count: u32,
    device_descriptor_size: u32,
    input_report_info: usize,
    output_report_info: usize,
    feature_report_info: usize,
    controller_axis_info: usize,
    controller_button_info: usize,
    controller_switch_info: usize,
    keyboard_info: usize,
    mouse_info: usize,
    touch_sensor_info: usize,
    motion_info: usize,
    arcade_stick_info: usize,
    flight_stick_info: usize,
    gamepad_info: usize,
    racing_wheel_info: usize,
    ui_navigation_info: usize,
    force_feedback_motor_info: usize,
    haptic_feedback_motor_info: usize,
    display_name: usize,
    device_strings: usize,
    device_descriptor_data: usize,
    supported_system_buttons: u32,
}

const GI_DEVICE_FAMILY_XBOX_ONE: i32 = 1;
const GI_DEVICE_CAP_WIRELESS: u32 = 0x10;
const GI_SYSTEM_BUTTON_GUIDE: u32 = 0x1;
const GI_SYSTEM_BUTTON_SHARE: u32 = 0x2;

/// Identifiant `APP_LOCAL_DEVICE_ID` de la manette agrégée, partagé avec
/// `XUserFindControllerForUserWithUiResult` pour que le titre associe la
/// manette à l'utilisateur.
pub(crate) const GI_GAMEPAD_DEVICE_ID: [u8; 32] = {
    let mut id = [0u8; 32];
    let src = *b"scarletbridge-pad";
    let mut i = 0;
    while i < src.len() {
        id[i] = src[i];
        i += 1;
    }
    id[31] = 1;
    id
};

const _: () = {
    assert!(size_of::<GiDeviceInfo>() == 328);
    assert!(core::mem::offset_of!(GiDeviceInfo, usage) == 12);
    assert!(core::mem::offset_of!(GiDeviceInfo, hardware_version) == 16);
    assert!(core::mem::offset_of!(GiDeviceInfo, device_id) == 32);
    assert!(core::mem::offset_of!(GiDeviceInfo, device_family) == 96);
    assert!(core::mem::offset_of!(GiDeviceInfo, supported_input) == 104);
    assert!(core::mem::offset_of!(GiDeviceInfo, input_report_info) == 160);
    assert!(core::mem::offset_of!(GiDeviceInfo, supported_system_buttons) == 320);
};

static GI_DEVICE_INFO: GiDeviceInfo = GiDeviceInfo {
    info_size: 328,
    vendor_id: 0,
    product_id: 0,
    revision_number: 0,
    interface_number: 0,
    collection_number: 0,
    usage: GiUsage { page: 0, id: 0 },
    hardware_version: GiVersion {
        major: 0,
        minor: 0,
        build: 0,
        revision: 0,
    },
    firmware_version: GiVersion {
        major: 0,
        minor: 0,
        build: 0,
        revision: 0,
    },
    device_id: GI_GAMEPAD_DEVICE_ID,
    device_root_id: GI_GAMEPAD_DEVICE_ID,
    device_family: GI_DEVICE_FAMILY_XBOX_ONE,
    capabilities: GI_DEVICE_CAP_WIRELESS,
    supported_input: GAMEINPUT_KIND_GAMEPAD,
    supported_rumble_motors: 0,
    input_report_count: 0,
    output_report_count: 0,
    feature_report_count: 0,
    controller_axis_count: 0,
    controller_button_count: 0,
    controller_switch_count: 0,
    touch_point_count: 0,
    touch_sensor_count: 0,
    force_feedback_motor_count: 0,
    haptic_feedback_motor_count: 0,
    device_string_count: 0,
    device_descriptor_size: 0,
    input_report_info: 0,
    output_report_info: 0,
    feature_report_info: 0,
    controller_axis_info: 0,
    controller_button_info: 0,
    controller_switch_info: 0,
    keyboard_info: 0,
    mouse_info: 0,
    touch_sensor_info: 0,
    motion_info: 0,
    arcade_stick_info: 0,
    flight_stick_info: 0,
    gamepad_info: 0,
    racing_wheel_info: 0,
    ui_navigation_info: 0,
    force_feedback_motor_info: 0,
    haptic_feedback_motor_info: 0,
    display_name: 0,
    device_strings: 0,
    device_descriptor_data: 0,
    supported_system_buttons: GI_SYSTEM_BUTTON_GUIDE | GI_SYSTEM_BUTTON_SHARE,
};

extern "win64" fn gi_device_qi(
    this: *mut ComHeader,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> HResult {
    com_query_interface_list("IGameInputDevice", this, riid, ppv, &[])
}

extern "win64" fn gi_device_get_info(this: *mut GameInputDeviceObject) -> *const GiDeviceInfo {
    if !this.is_null() {
        // SAFETY: `this` est un GameInputDeviceObject vivant.
        if unsafe { (*this).keyboard } {
            return keyboard_device_info();
        }
    }
    &raw const GI_DEVICE_INFO
}

fn keyboard_device_info() -> &'static GiDeviceInfo {
    static INFO: std::sync::OnceLock<GiDeviceInfo> = std::sync::OnceLock::new();
    INFO.get_or_init(|| {
        let mut info = GI_DEVICE_INFO;
        let mut id = [0u8; 32];
        id[..17].copy_from_slice(b"scarletbridge-kbd");
        id[31] = 2;
        info.device_id = id;
        info.device_root_id = id;
        info.supported_input = GAMEINPUT_KIND_KEYBOARD;
        info.supported_system_buttons = 0;
        info.capabilities = 0;
        info
    })
}

extern "win64" fn gi_device_get_status(_this: *mut GameInputDeviceObject) -> u32 {
    // L'appareil agrégé du HLE existe toujours : sur console, la manette est
    // présente dès le boot. L'état SDL3 sert seulement à remplir les lectures.
    GAMEINPUT_DEVICE_CONNECTED | GAMEINPUT_DEVICE_INPUT_ENABLED
}

const fn build_gi_device_vtbl() -> GameInputDeviceVtbl {
    let mut slots = [vslot(gi_noop as *const c_void); 21];
    slots[0] = vslot(gi_device_qi as *const c_void);
    slots[1] = vslot(com_add_ref as *const c_void);
    slots[2] = vslot(com_release as *const c_void);
    slots[3] = vslot(gi_device_get_info as *const c_void); // GetDeviceInfo
    slots[4] = vslot(gi_device_get_status as *const c_void); // GetDeviceStatus
    // slots 5..20 : GetBatteryState / rumble / force feedback / raw reports → gi_noop.
    GameInputDeviceVtbl { slots }
}

static GI_DEVICE_VTBL: GameInputDeviceVtbl = build_gi_device_vtbl();

/// Device « agrégé » unique partagé par tout le HLE (jamais libéré, cohérent avec
/// [`ComHeader::release`]).
fn shared_gameinput_device() -> *mut c_void {
    static DEVICE: OnceLock<usize> = OnceLock::new();
    let p = *DEVICE.get_or_init(|| {
        Box::into_raw(Box::new(GameInputDeviceObject {
            header: ComHeader::new((&raw const GI_DEVICE_VTBL).cast()),
            keyboard: false,
        })) as usize
    });
    p as *mut c_void
}

/// Device clavier agrégé, pour les titres qui attendent aussi un clavier.
fn shared_keyboard_device() -> *mut c_void {
    static DEVICE: OnceLock<usize> = OnceLock::new();
    let p = *DEVICE.get_or_init(|| {
        Box::into_raw(Box::new(GameInputDeviceObject {
            header: ComHeader::new((&raw const GI_DEVICE_VTBL).cast()),
            keyboard: true,
        })) as usize
    });
    p as *mut c_void
}

extern "win64" fn gi_create_aggregate_device(
    _this: *mut GameInputObject,
    _input_kind: u32,
    out_device: *mut *mut c_void,
) -> HResult {
    if out_device.is_null() {
        return E_POINTER;
    }
    // SAFETY: `out_device` vérifié non-nul.
    unsafe { *out_device = shared_gameinput_device() };
    S_OK
}

/// `FindDeviceFromId` / `FindDeviceFromObject` / `FindDeviceFromPlatformHandle` /
/// `FindDeviceFromPlatformString` : le HLE expose un unique device agrégé, quel que soit le
/// critère de recherche (aucune énumération réelle de hardware).
extern "win64" fn gi_find_device(
    _this: *mut GameInputObject,
    _value: *mut c_void,
    out_device: *mut *mut c_void,
) -> HResult {
    if out_device.is_null() {
        return E_POINTER;
    }
    // SAFETY: `out_device` vérifié non-nul.
    unsafe { *out_device = shared_gameinput_device() };
    S_OK
}

extern "win64" fn gi_enable_oem_device_support(
    _this: *mut GameInputObject,
    _vendor_id: u16,
    _product_id: u16,
    _interface_number: u8,
    _collection_number: u8,
) {
    // no-op
}

extern "win64" fn gi_set_focus_policy(_this: *mut GameInputObject, _policy: u32) {
    // no-op
}

const fn build_gi_vtbl() -> GameInputVtbl {
    let mut slots = [vslot(gi_noop as *const c_void); 22];
    slots[0] = vslot(gi_qi as *const c_void);
    slots[1] = vslot(com_add_ref as *const c_void);
    slots[2] = vslot(com_release as *const c_void);
    slots[3] = vslot(gi_get_current_timestamp as *const c_void); // GetCurrentTimestamp
    slots[4] = vslot(gi_get_current_reading as *const c_void); // GetCurrentReading
    slots[5] = vslot(gi_get_next_reading as *const c_void); // GetNextReading
    slots[6] = vslot(gi_get_previous_reading as *const c_void); // GetPreviousReading
    slots[7] = vslot(gi_get_temporal_reading as *const c_void); // GetTemporalReading
    slots[8] = vslot(gi_register_reading_callback as *const c_void); // RegisterReadingCallback
    slots[9] = vslot(gi_register_device_callback as *const c_void); // RegisterDeviceCallback
    slots[10] = vslot(gi_register_system_button_callback as *const c_void); // RegisterSystemButtonCallback
    slots[11] = vslot(gi_register_keyboard_layout_callback as *const c_void); // RegisterKeyboardLayoutCallback
    slots[12] = vslot(gi_stop_callback as *const c_void); // StopCallback
    slots[13] = vslot(gi_unregister_callback as *const c_void); // UnregisterCallback
    slots[14] = vslot(gi_create_dispatcher as *const c_void); // CreateDispatcher
    slots[15] = vslot(gi_create_aggregate_device as *const c_void); // CreateAggregateDevice
    slots[16] = vslot(gi_find_device as *const c_void); // FindDeviceFromId
    slots[17] = vslot(gi_find_device as *const c_void); // FindDeviceFromObject
    slots[18] = vslot(gi_find_device as *const c_void); // FindDeviceFromPlatformHandle
    slots[19] = vslot(gi_find_device as *const c_void); // FindDeviceFromPlatformString
    slots[20] = vslot(gi_enable_oem_device_support as *const c_void); // EnableOemDeviceSupport
    slots[21] = vslot(gi_set_focus_policy as *const c_void); // SetFocusPolicy
    GameInputVtbl { slots }
}

static GI_VTBL: GameInputVtbl = build_gi_vtbl();

extern "win64" fn GameInputCreate(out_gi: *mut *mut c_void) -> HResult {
    ffi_guard!("gameinput", "GameInputCreate", E_POINTER, {
        if out_gi.is_null() {
            return E_POINTER;
        }
        let gi = Box::new(GameInputObject {
            header: ComHeader::new((&raw const GI_VTBL).cast()),
        });
        // SAFETY: `out_gi` vérifié non-nul.
        unsafe {
            *out_gi = Box::into_raw(gi).cast();
        }
        sb_info!("gameinput", "GameInputCreate() -> IGameInput (SDL3 natif)");
        S_OK
    })
}

// ---------- AMD FidelityFX SDK (`amd_fidelityfx_*_xbox.dll` → FSR Vulkan) ----------

extern "win64" fn ffxCreateContext(
    out_ctx: *mut *mut c_void,
    _desc: *const c_void,
    _mem_cb: *const c_void,
) -> i32 {
    if !out_ctx.is_null() {
        // SAFETY: non-nul.
        unsafe {
            *out_ctx = 0xFF00_0001usize as *mut c_void;
        }
    }
    sb_info!("fsr", "ffxCreateContext() -> FFX_API_RETURN_OK");
    0
}

extern "win64" fn ffxDestroyContext(_ctx: *mut *mut c_void, _mem_cb: *const c_void) -> i32 {
    0
}

extern "win64" fn ffxConfigure(_ctx: *mut *mut c_void, _desc: *const c_void) -> i32 {
    0
}

extern "win64" fn ffxQuery(_ctx: *mut *mut c_void, _desc: *const c_void) -> i32 {
    0
}

extern "win64" fn ffxDispatch(_ctx: *mut *mut c_void, _desc: *const c_void) -> i32 {
    0
}

extern "win64" fn ffxGetInterface(_out_iface: *mut c_void) -> i32 {
    sb_info!(
        "fsr",
        "ffxGetInterface() -> pont AMD FidelityFX FSR Vulkan prêt"
    );
    0
}

extern "win64" fn ffxFsr2ContextCreate(_ctx: *mut c_void, _desc: *const c_void) -> i32 {
    sb_info!("fsr", "ffxFsr2ContextCreate() -> FFX_OK");
    0
}

extern "win64" fn ffxFsr2ContextDispatch(_ctx: *mut c_void, _desc: *const c_void) -> i32 {
    0
}

extern "win64" fn ffxFsr2ContextDestroy(_ctx: *mut c_void) -> i32 {
    0
}

// ---------- Xbox Raytracing BVH (`XboxBvhBuilder.dll`) ----------

#[repr(C)]
pub struct D3D12RaytracingPrebuildInfo {
    pub result_data_max_size: u64,
    pub scratch_data_size: u64,
    pub update_scratch_data_size: u64,
}

/// Alignement minimal DXR (`D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BYTE_ALIGNMENT`).
/// Sur Series X, un BVH (même vide) occupe au moins un en-tête de 256 octets : les titres
/// passent directement `result_data_max_size` à un allocateur GPU aligné sur 256 octets qui
/// rejette une taille nulle.
pub const DXR_BVH_MIN_BYTES: u64 = 256;

/// Point d'entrée C hérité : même sémantique que la méthode `XboxBvhBuilder` (taille minimale
/// alignée DXR de 256 octets en l'absence de backend `VK_KHR_acceleration_structure`).
extern "win64" fn XboxBvhGetPrebuildInfo(
    _desc: *const c_void,
    out_info: *mut D3D12RaytracingPrebuildInfo,
) {
    if !out_info.is_null() {
        // SAFETY: `out_info` vérifié non-nul.
        unsafe {
            *out_info = D3D12RaytracingPrebuildInfo {
                result_data_max_size: DXR_BVH_MIN_BYTES,
                scratch_data_size: DXR_BVH_MIN_BYTES,
                update_scratch_data_size: DXR_BVH_MIN_BYTES,
            };
        }
    }
    sb_debug!(
        "bvh",
        "XboxBvhGetPrebuildInfo() -> {DXR_BVH_MIN_BYTES}o (en-tête BVH minimal, backend AS absent)"
    );
}

extern "win64" fn XboxBvhBuild(_desc: *const c_void) -> HResult {
    sb_stub!(
        "bvh",
        "XboxBvhBuild",
        "pas de backend VK_KHR_acceleration_structure -> DXGI_ERROR_UNSUPPORTED"
    );
    DXGI_ERROR_UNSUPPORTED
}

// ---------- Vidéo Bink 2 Scarlett (`Bink2Scarlett.dll` → FFmpeg libavcodec) ----------

extern "win64" fn BinkOpen(_name: *const i8, _flags: u32) -> *mut c_void {
    sb_stub!(
        "bink2",
        "BinkOpen",
        "décodage vidéo Bink2 (libavcodec système disponible)"
    );
    ptr::null_mut()
}

extern "win64" fn BinkClose(_bink: *mut c_void) {}
extern "win64" fn BinkDoFrame(_bink: *mut c_void) -> i32 {
    0
}
extern "win64" fn BinkWait(_bink: *mut c_void) -> i32 {
    0
}
extern "win64" fn BinkNextFrame(_bink: *mut c_void) {}

// ---------- xmem.dll : pages physiques émulées, XMemVirtualAlloc & statistiques ----------
//
// Les signatures suivantes ne sont pas documentées publiquement ; elles sont **déduites**
// d'appels observés et calquées sur la famille Win32 AWE (`AllocateUserPhysicalPages`,
// `MapUserPhysicalPages[Scatter]`, `FreeUserPhysicalPages`) sans handle de processus :
//   BOOL  XMemAllocatePhysicalPages(ULONG_PTR Flags, ULONG_PTR* InOutCount, ULONG_PTR* PageArray)
//   BOOL  XMemMapPhysicalPages(void* Va, ULONG_PTR Count, const ULONG_PTR* PageArray)
//   BOOL  XMemMapPhysicalPagesScatter(void** VaArray, ULONG_PTR Count, const ULONG_PTR* PageArray)
//   BOOL  XMemFreePhysicalPages(ULONG_PTR Count, ULONG_PTR* PageArray)        (le moins certain)
//   void* XMemVirtualAlloc(void* Address, SIZE_T Size, DWORD AllocationType,
//                          ULONG64 Attributes, DWORD Protect)
//   HRESULT XMemTransferMemory(ULONG Direction, SIZE_T Size)
//   HRESULT XMemGetWorkingSetStatistics(ULONG Kind, XMEM_WORKING_SET_STATISTICS* Out)
//   BOOL  XMemIsToolsMemAvailable(void)
//
// Émulation : une « page physique » = 64 KiB d'un `memfd` partageable. Le mappage
// (`mmap(MAP_SHARED | MAP_FIXED)`) d'une même page à plusieurs adresses virtuelles rend les
// écritures visibles par toutes les vues, comme sur console.

/// Taille d'une page physique Xbox émulée (64 KiB).
pub const XMEM_PHYSICAL_PAGE_SIZE: usize = 64 * 1024;
/// Pas entre deux PFN de pages physiques 64 KiB : sous Windows/GameOS AWE, les PFN sont exprimés
/// en unités de pages matérielles de 4 KiB (`64 KiB / 4 KiB = 16`, 4 bits bas toujours nuls).
pub const XMEM_PFN_STRIDE: usize = XMEM_PHYSICAL_PAGE_SIZE / 4096;
const XMEM_LARGE_PAGE_SIZE: usize = 2 * 1024 * 1024;

const MEM_COMMIT: u32 = 0x0000_1000;
const MEM_RESERVE: u32 = 0x0000_2000;
/// Bit de mode « pages 64 KiB » observé dans `AllocationType` (même valeur que `MEM_PHYSICAL`).
const XMEM_MEM_64K_PAGES: u32 = 0x0040_0000;
/// `MEM_REPLACE_PLACEHOLDER` (API de placeholders Windows 10+).
const MEM_REPLACE_PLACEHOLDER: u32 = 0x0000_4000;
/// `MEM_LARGE_PAGES` : pages 2 MiB.
const MEM_LARGE_PAGES: u32 = 0x2000_0000;

/// Protections graphiques `winnt.h` (sans effet côté CPU, masquées).
const PAGE_GRAPHICS_MASK: u32 = 0x0000_0800 // PAGE_GRAPHICS_NOACCESS
    | 0x0000_1000 // PAGE_GRAPHICS_READONLY
    | 0x0000_2000 // PAGE_GRAPHICS_READWRITE
    | 0x0000_4000 // PAGE_GRAPHICS_EXECUTE
    | 0x0000_8000 // PAGE_GRAPHICS_EXECUTE_READ
    | 0x0001_0000 // PAGE_GRAPHICS_EXECUTE_READWRITE
    | 0x0002_0000 // PAGE_GRAPHICS_COHERENT
    | 0x0004_0000; // PAGE_GRAPHICS_NOCACHE
const PAGE_MODIFIERS_MASK: u32 = 0x100 | 0x200 | 0x400; // GUARD | NOCACHE | WRITECOMBINE

const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_INVALID_ADDRESS: u32 = 487;

/// Sortie de `XMemGetWorkingSetStatistics(kind, stats)` (ABI mesurée FSR / Xbox Series) :
/// `+0` = budget mémoire total titre (RAM physique hôte ou repli 12 GiB), `+8` = working set courant.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct XMemWorkingSetStatistics {
    pub title_memory_limit_bytes: u64,
    pub current_working_set_bytes: u64,
}

const _: () = {
    assert!(size_of::<XMemWorkingSetStatistics>() == 16);
    assert!(core::mem::offset_of!(XMemWorkingSetStatistics, current_working_set_bytes) == 8);
};

struct PhysBacking {
    fd: std::os::fd::OwnedFd,
}

struct PhysFrame {
    backing: Arc<PhysBacking>,
    offset: i64,
}

#[derive(Clone, Copy)]
struct XmemRegion {
    size: usize,
    prot: i32,
}

#[derive(Default)]
struct XmemState {
    next_pfn: usize,
    /// PFN libérés par `XMemFreePhysicalPages`, réutilisés pour garder l'espace PFN compact
    /// (les titres peuvent tasser les PFN 64 KiB sur 21 bits après `>> 4`).
    free_pfns: Vec<usize>,
    frames: HashMap<usize, PhysFrame>,
    /// Réservations `XMemVirtualAlloc` : base -> région.
    regions: std::collections::BTreeMap<usize, XmemRegion>,
    /// Vues de pages physiques : VA (64 KiB) -> PFN.
    mappings: HashMap<usize, usize>,
}

static XMEM_STATE: LazyLock<Mutex<XmemState>> = LazyLock::new(|| {
    Mutex::new(XmemState {
        next_pfn: 0x0001_0000,
        ..Default::default()
    })
});

/// Écrit `bytes` dans la page physique XMem identifiée par `pfn` (à l'offset `off`) via `pwrite`
/// sur le `memfd` sous-jacent (toute vue `XMemMapPhysicalPages` en `MAP_SHARED` voit les données).
/// Retourne `None` si `pfn` n'est pas un PFN XMem connu (repli VA brute pour les tests).
pub(crate) fn xmem_write_physical_page(pfn: usize, off: usize, bytes: &[u8]) -> Option<bool> {
    let (backing, frame_off) = {
        let st = XMEM_STATE.lock();
        let frame = st.frames.get(&pfn)?;
        (Arc::clone(&frame.backing), frame.offset)
    };
    if off.saturating_add(bytes.len()) > 65_536 {
        return Some(false);
    }
    let fd = std::os::fd::AsRawFd::as_raw_fd(&backing.fd);
    let mut written = 0usize;
    while written < bytes.len() {
        // SAFETY: `fd` est un `memfd` vivant (tenu par `backing`), `bytes` est valide.
        let n = unsafe {
            libc::pwrite(
                fd,
                bytes.as_ptr().add(written).cast(),
                bytes.len() - written,
                frame_off + (off + written) as i64,
            )
        };
        if n <= 0 {
            return Some(false);
        }
        written += n as usize;
    }
    Some(true)
}

/// Convertit une protection Win32 (+ bits graphiques/modificateurs masqués) en `PROT_*`.
fn xmem_protect_to_posix(protect: u32) -> Option<i32> {
    let base = protect & !(PAGE_GRAPHICS_MASK | PAGE_MODIFIERS_MASK);
    let graphics_only = base == 0 && (protect & PAGE_GRAPHICS_MASK) != 0;
    Some(match base {
        0 if graphics_only => libc::PROT_READ | libc::PROT_WRITE,
        0x01 => libc::PROT_NONE,
        0x02 => libc::PROT_READ,
        0x04 | 0x08 => libc::PROT_READ | libc::PROT_WRITE,
        0x10 | 0x20 => libc::PROT_READ | libc::PROT_EXEC,
        0x40 | 0x80 => libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
        _ => return None,
    })
}

fn xmem_fail<T>(err: u32, value: T) -> T {
    sb_loader::set_last_error(err);
    value
}

/// Trouve la réservation contenant `[addr, addr + len)`.
fn xmem_region_for(st: &XmemState, addr: usize, len: usize) -> Option<(usize, XmemRegion)> {
    let (&base, region) = st.regions.range(..=addr).next_back()?;
    let end = addr.checked_add(len)?;
    (end <= base + region.size).then_some((base, *region))
}

/// Vrai si `[addr, addr + len)` appartient entièrement à une réservation `XMemVirtualAlloc`.
pub(crate) fn is_xmem_range(addr: usize, len: usize) -> bool {
    let st = XMEM_STATE.lock();
    xmem_region_for(&st, addr, len).is_some()
}

/// Vrai si `addr` appartient à une réservation `XMemVirtualAlloc` (mémoire fournie par le titre).
pub(crate) fn is_xmem_address(addr: usize) -> bool {
    is_xmem_range(addr, 1)
}

/// Retourne `(base, taille)` de la réservation `XMemVirtualAlloc` contenant `addr`, le cas échéant.
pub(crate) fn xmem_owning_range(addr: usize) -> Option<(usize, usize)> {
    let st = XMEM_STATE.lock();
    xmem_region_for(&st, addr, 1).map(|(base, r)| (base, r.size))
}

/// Réserve de test : une région XMem de `size` octets, pour les tests des autres modules.
#[cfg(test)]
pub(crate) fn xmem_test_region(size: usize) -> usize {
    XMemVirtualAlloc(ptr::null_mut(), size, MEM_RESERVE, 0x2, 0x04) as usize
}

/// Région XMem commise (RW) pour les tests vérifiant les écritures directes en mémoire unifiée.
#[cfg(test)]
pub(crate) fn xmem_test_committed_region(size: usize) -> usize {
    XMemVirtualAlloc(ptr::null_mut(), size, MEM_RESERVE | MEM_COMMIT, 0x2, 0x04) as usize
}

/// Remplace une page par une réserve sans accès (décommit d'une vue physique).
fn xmem_decommit_page(st: &mut XmemState, va: usize) -> bool {
    st.mappings.remove(&va);
    // SAFETY: `va` appartient à une réservation `XMemVirtualAlloc` possédée par l'émulateur.
    let p = unsafe {
        libc::mmap(
            va as *mut libc::c_void,
            XMEM_PHYSICAL_PAGE_SIZE,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    p != libc::MAP_FAILED
}

fn xmem_map_page(st: &mut XmemState, va: usize, pfn: usize, prot: i32) -> bool {
    let Some(frame) = st.frames.get(&pfn) else {
        return false;
    };
    use std::os::fd::AsRawFd;
    // SAFETY: `va` est alignée 64 KiB dans une réservation possédée ; MAP_FIXED remplace
    // uniquement cette page par une vue partagée du memfd.
    let p = unsafe {
        libc::mmap(
            va as *mut libc::c_void,
            XMEM_PHYSICAL_PAGE_SIZE,
            prot,
            libc::MAP_SHARED | libc::MAP_FIXED,
            frame.backing.fd.as_raw_fd(),
            frame.offset,
        )
    };
    if p == libc::MAP_FAILED {
        return false;
    }
    st.mappings.insert(va, pfn);
    true
}

extern "win64" fn XMemAllocatePhysicalPages(
    flags: usize,
    inout_count: *mut usize,
    page_array: *mut usize,
) -> WinBool {
    ffi_guard!(CHANNEL, "XMemAllocatePhysicalPages", WIN_FALSE, {
        if inout_count.is_null() || page_array.is_null() {
            return xmem_fail(ERROR_INVALID_PARAMETER, WIN_FALSE);
        }
        // SAFETY: `inout_count` vérifié non-nul.
        let requested = unsafe { *inout_count };
        let Some(bytes) = requested
            .checked_mul(XMEM_PHYSICAL_PAGE_SIZE)
            .filter(|&b| b > 0 && i64::try_from(b).is_ok())
        else {
            return xmem_fail(ERROR_INVALID_PARAMETER, WIN_FALSE);
        };
        // SAFETY: nom C statique ; memfd anonyme non exécutable.
        let raw = unsafe { libc::memfd_create(c"sb-xmem-phys".as_ptr(), libc::MFD_CLOEXEC) };
        if raw < 0 {
            // SAFETY: `inout_count` non-nul ; allocation partielle = 0 page.
            unsafe { *inout_count = 0 };
            return xmem_fail(ERROR_NOT_ENOUGH_MEMORY, WIN_FALSE);
        }
        // SAFETY: `raw` est un descripteur fraîchement créé et possédé.
        let fd = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(raw) };
        use std::os::fd::AsRawFd;
        // SAFETY: `fd` valide ; taille positive représentable en `off_t`.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), bytes as i64) } != 0 {
            // SAFETY: `inout_count` non-nul.
            unsafe { *inout_count = 0 };
            return xmem_fail(ERROR_NOT_ENOUGH_MEMORY, WIN_FALSE);
        }
        let backing = Arc::new(PhysBacking { fd });
        let mut st = XMEM_STATE.lock();
        for i in 0..requested {
            let pfn = if let Some(reused) = st.free_pfns.pop() {
                reused
            } else {
                let p = st.next_pfn;
                st.next_pfn += XMEM_PFN_STRIDE;
                p
            };
            st.frames.insert(
                pfn,
                PhysFrame {
                    backing: Arc::clone(&backing),
                    offset: (i * XMEM_PHYSICAL_PAGE_SIZE) as i64,
                },
            );
            // SAFETY: le tableau de l'appelant contient `requested` entrées (contrat AWE).
            unsafe { *page_array.add(i) = pfn };
        }
        // SAFETY: `inout_count` non-nul ; toutes les pages demandées ont été allouées.
        unsafe { *inout_count = requested };
        sb_trace!(
            "xmem",
            "XMemAllocatePhysicalPages(flags={flags:#x}, count={requested}) -> TRUE"
        );
        WIN_TRUE
    })
}

extern "win64" fn XMemFreePhysicalPages(count: usize, page_array: *const usize) -> WinBool {
    ffi_guard!(CHANNEL, "XMemFreePhysicalPages", WIN_FALSE, {
        if page_array.is_null() || count == 0 {
            return xmem_fail(ERROR_INVALID_PARAMETER, WIN_FALSE);
        }
        let mut st = XMEM_STATE.lock();
        if count > st.frames.len() {
            return xmem_fail(ERROR_INVALID_PARAMETER, WIN_FALSE);
        }
        // SAFETY: tableau de `count` PFN fourni par l'appelant (taille bornée ci-dessus).
        let pfns = unsafe { std::slice::from_raw_parts(page_array, count) };
        if pfns.iter().any(|p| !st.frames.contains_key(p)) {
            return xmem_fail(ERROR_INVALID_PARAMETER, WIN_FALSE);
        }
        let freed: std::collections::HashSet<usize> = pfns.iter().copied().collect();
        let views: Vec<usize> = st
            .mappings
            .iter()
            .filter(|&(_, mapped)| freed.contains(mapped))
            .map(|(&va, _)| va)
            .collect();
        for va in views {
            xmem_decommit_page(&mut st, va);
        }
        for &pfn in pfns {
            if st.frames.remove(&pfn).is_some() {
                st.free_pfns.push(pfn);
            }
        }
        WIN_TRUE
    })
}

extern "win64" fn XMemMapPhysicalPages(
    va: *mut c_void,
    count: usize,
    page_array: *const usize,
) -> WinBool {
    ffi_guard!(CHANNEL, "XMemMapPhysicalPages", WIN_FALSE, {
        let base = va as usize;
        if base == 0 || count == 0 || !base.is_multiple_of(XMEM_PHYSICAL_PAGE_SIZE) {
            return xmem_fail(ERROR_INVALID_PARAMETER, WIN_FALSE);
        }
        let Some(len) = count.checked_mul(XMEM_PHYSICAL_PAGE_SIZE) else {
            return xmem_fail(ERROR_INVALID_PARAMETER, WIN_FALSE);
        };
        let mut st = XMEM_STATE.lock();
        let Some((_, region)) = xmem_region_for(&st, base, len) else {
            return xmem_fail(ERROR_INVALID_ADDRESS, WIN_FALSE);
        };
        if page_array.is_null() {
            for i in 0..count {
                xmem_decommit_page(&mut st, base + i * XMEM_PHYSICAL_PAGE_SIZE);
            }
            return WIN_TRUE;
        }
        // SAFETY: tableau de `count` PFN fourni par l'appelant.
        let pfns = unsafe { std::slice::from_raw_parts(page_array, count) };
        // PFN 0 = démappage explicite de cet emplacement virtuel (sentinelle GameOS/AWE).
        if pfns.iter().any(|&p| p != 0 && !st.frames.contains_key(&p)) {
            return xmem_fail(ERROR_INVALID_PARAMETER, WIN_FALSE);
        }
        let prot = if region.prot == libc::PROT_NONE {
            libc::PROT_READ | libc::PROT_WRITE
        } else {
            region.prot
        };
        for (i, &pfn) in pfns.iter().enumerate() {
            let slot_va = base + i * XMEM_PHYSICAL_PAGE_SIZE;
            let ok = if pfn == 0 {
                xmem_decommit_page(&mut st, slot_va)
            } else {
                xmem_map_page(&mut st, slot_va, pfn, prot)
            };
            if !ok {
                return xmem_fail(ERROR_NOT_ENOUGH_MEMORY, WIN_FALSE);
            }
        }
        WIN_TRUE
    })
}

extern "win64" fn XMemMapPhysicalPagesScatter(
    va_array: *const *mut c_void,
    count: usize,
    page_array: *const usize,
) -> WinBool {
    ffi_guard!(CHANNEL, "XMemMapPhysicalPagesScatter", WIN_FALSE, {
        if va_array.is_null() || count == 0 {
            return xmem_fail(ERROR_INVALID_PARAMETER, WIN_FALSE);
        }
        // SAFETY: tableau de `count` adresses fourni par l'appelant.
        let vas = unsafe { std::slice::from_raw_parts(va_array, count) };
        let pfns = if page_array.is_null() {
            None
        } else {
            // SAFETY: tableau de `count` PFN fourni par l'appelant.
            Some(unsafe { std::slice::from_raw_parts(page_array, count) })
        };
        let mut st = XMEM_STATE.lock();
        let mut prots = Vec::with_capacity(count);
        for (i, &va) in vas.iter().enumerate() {
            let a = va as usize;
            if a == 0 || !a.is_multiple_of(XMEM_PHYSICAL_PAGE_SIZE) {
                return xmem_fail(ERROR_INVALID_PARAMETER, WIN_FALSE);
            }
            let Some((_, region)) = xmem_region_for(&st, a, XMEM_PHYSICAL_PAGE_SIZE) else {
                return xmem_fail(ERROR_INVALID_ADDRESS, WIN_FALSE);
            };
            if let Some(p) = pfns
                && p[i] != 0
                && !st.frames.contains_key(&p[i])
            {
                return xmem_fail(ERROR_INVALID_PARAMETER, WIN_FALSE);
            }
            prots.push(if region.prot == libc::PROT_NONE {
                libc::PROT_READ | libc::PROT_WRITE
            } else {
                region.prot
            });
        }
        for (i, &va) in vas.iter().enumerate() {
            let ok = match pfns {
                Some(p) if p[i] != 0 => xmem_map_page(&mut st, va as usize, p[i], prots[i]),
                _ => xmem_decommit_page(&mut st, va as usize),
            };
            if !ok {
                return xmem_fail(ERROR_NOT_ENOUGH_MEMORY, WIN_FALSE);
            }
        }
        WIN_TRUE
    })
}

extern "win64" fn XMemVirtualAlloc(
    address: *mut c_void,
    size: usize,
    allocation_type: u32,
    attributes: u64,
    protect: u32,
) -> *mut c_void {
    ffi_guard!(CHANNEL, "XMemVirtualAlloc", ptr::null_mut(), {
        if size == 0 || allocation_type & (MEM_COMMIT | MEM_RESERVE) == 0 {
            return xmem_fail(ERROR_INVALID_PARAMETER, ptr::null_mut());
        }
        let Some(prot) = xmem_protect_to_posix(protect) else {
            return xmem_fail(ERROR_INVALID_PARAMETER, ptr::null_mut());
        };
        let known = MEM_COMMIT
            | MEM_RESERVE
            | MEM_REPLACE_PLACEHOLDER
            | XMEM_MEM_64K_PAGES
            | MEM_LARGE_PAGES;
        if allocation_type & !known != 0 {
            sb_debug!(
                "xmem",
                "XMemVirtualAlloc: bits AllocationType inconnus {:#x} acceptés",
                allocation_type & !known
            );
        }
        let granularity = if allocation_type & MEM_LARGE_PAGES != 0 {
            XMEM_LARGE_PAGE_SIZE
        } else {
            XMEM_PHYSICAL_PAGE_SIZE
        };
        let mut st = XMEM_STATE.lock();

        // Commit seul dans une réservation existante.
        if allocation_type & MEM_RESERVE == 0 && !address.is_null() {
            let start = (address as usize) & !0xFFF;
            let end = (address as usize)
                .saturating_add(size)
                .next_multiple_of(4096);
            if xmem_region_for(&st, start, end - start).is_none() {
                return xmem_fail(ERROR_INVALID_ADDRESS, ptr::null_mut());
            }
            // SAFETY: plage alignée sur page, incluse dans une réservation possédée.
            if unsafe { libc::mprotect(start as *mut libc::c_void, end - start, prot) } != 0 {
                return xmem_fail(ERROR_NOT_ENOUGH_MEMORY, ptr::null_mut());
            }
            return start as *mut c_void;
        }

        // `MEM_REPLACE_PLACEHOLDER` : la plage est un placeholder issu d'une réservation précédente
        // (scindée par `VirtualFree(.., MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER)`) ; on la remappe
        // à l'adresse exacte, sans réaligner sur la granularité des grandes pages.
        if allocation_type & MEM_REPLACE_PLACEHOLDER != 0 && !address.is_null() {
            let start = (address as usize) & !0xFFF;
            let Some(end) = (address as usize)
                .checked_add(size)
                .map(|e| e.next_multiple_of(4096))
            else {
                return xmem_fail(ERROR_INVALID_PARAMETER, ptr::null_mut());
            };
            if xmem_region_for(&st, start, end - start).is_none() {
                return xmem_fail(ERROR_INVALID_ADDRESS, ptr::null_mut());
            }
            let map_prot = if allocation_type & MEM_COMMIT != 0 {
                prot
            } else {
                libc::PROT_NONE
            };
            // SAFETY: plage incluse dans une réservation `XMemVirtualAlloc` possédée par l'émulateur.
            let p = unsafe {
                libc::mmap(
                    start as *mut libc::c_void,
                    end - start,
                    map_prot,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_FIXED,
                    -1,
                    0,
                )
            };
            if p == libc::MAP_FAILED {
                return xmem_fail(ERROR_NOT_ENOUGH_MEMORY, ptr::null_mut());
            }
            sb_trace!(
                "xmem",
                "XMemVirtualAlloc(placeholder {start:#x}+{size:#x}, type={allocation_type:#x}) -> {start:#x}"
            );
            return start as *mut c_void;
        }

        let Some(len) = size.checked_next_multiple_of(granularity) else {
            return xmem_fail(ERROR_INVALID_PARAMETER, ptr::null_mut());
        };
        let map_prot = if allocation_type & MEM_COMMIT != 0 {
            prot
        } else {
            libc::PROT_NONE
        };
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let base = if !address.is_null() {
            let want = (address as usize) & !(granularity - 1);
            // SAFETY: MAP_FIXED_NOREPLACE n'écrase jamais un mapping existant.
            let p = unsafe {
                libc::mmap(
                    want as *mut libc::c_void,
                    len,
                    map_prot,
                    flags | libc::MAP_FIXED_NOREPLACE,
                    -1,
                    0,
                )
            };
            if p == libc::MAP_FAILED || p as usize != want {
                if p != libc::MAP_FAILED {
                    // SAFETY: plage obtenue ci-dessus, non utilisée.
                    unsafe { libc::munmap(p, len) };
                }
                return xmem_fail(ERROR_INVALID_ADDRESS, ptr::null_mut());
            }
            want
        } else {
            // Sur-réserve puis rogne pour aligner sur la granularité (64 KiB / 2 MiB).
            let total = len + granularity;
            // SAFETY: réservation anonyme fraîche.
            let p = unsafe { libc::mmap(ptr::null_mut(), total, map_prot, flags, -1, 0) };
            if p == libc::MAP_FAILED {
                return xmem_fail(ERROR_NOT_ENOUGH_MEMORY, ptr::null_mut());
            }
            let raw = p as usize;
            let aligned = raw.next_multiple_of(granularity);
            // SAFETY: rognage des bords non alignés de la réservation qui vient d'être créée.
            unsafe {
                if aligned > raw {
                    libc::munmap(raw as *mut libc::c_void, aligned - raw);
                }
                let tail = raw + total - (aligned + len);
                if tail > 0 {
                    libc::munmap((aligned + len) as *mut libc::c_void, tail);
                }
            }
            aligned
        };
        st.regions.insert(base, XmemRegion { size: len, prot });
        sb_trace!(
            "xmem",
            "XMemVirtualAlloc(size={size}, type={allocation_type:#x}, attrs={attributes:#x}, protect={protect:#x}) -> {base:#x}"
        );
        base as *mut c_void
    })
}

/// `BOOL XMemTransferMemory(XMEM_TRANSFER_TYPE direction, SIZE_T size)` : renvoie `TRUE` (1) en
/// cas de succès, `FALSE` (0) si `size == 0` (ABI GDK : les appelants testent `if (!XMemTransferMemory(...))`).
static XMEM_TRANSFERRED: AtomicUsize = AtomicUsize::new(0);

extern "win64" fn XMemTransferMemory(direction: u32, size: usize) -> WinBool {
    ffi_guard!(CHANNEL, "XMemTransferMemory", WIN_FALSE, {
        if size == 0 {
            return xmem_fail(ERROR_INVALID_PARAMETER, WIN_FALSE);
        }
        XMEM_TRANSFERRED.fetch_add(size, Ordering::AcqRel);
        sb_info!(
            "xmem",
            "XMemTransferMemory(direction={direction}, size={size}) -> TRUE (partition unique, budget non borné)"
        );
        WIN_TRUE
    })
}

fn proc_status_kib(field: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with(field))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
        })
        .unwrap_or(0)
}

fn host_total_phys_bytes() -> u64 {
    let fallback = 12u64 * 1024 * 1024 * 1024;
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("MemTotal:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
        })
        .map(|kib| kib.saturating_mul(1024))
        .filter(|&b| b > 0)
        .unwrap_or(fallback)
}

/// `BOOL XMemGetWorkingSetStatistics(UINT32 kind, XMEM_WORKING_SET_STATISTICS* out)` :
/// renvoie `TRUE` (1) si rempli, `FALSE` (0) sinon (un retour `0` signale « pas de données »).
extern "win64" fn XMemGetWorkingSetStatistics(
    kind: u32,
    out: *mut XMemWorkingSetStatistics,
) -> WinBool {
    ffi_guard!(CHANNEL, "XMemGetWorkingSetStatistics", WIN_FALSE, {
        if out.is_null() {
            return xmem_fail(ERROR_INVALID_PARAMETER, WIN_FALSE);
        }
        let stats = XMemWorkingSetStatistics {
            title_memory_limit_bytes: host_total_phys_bytes(),
            current_working_set_bytes: proc_status_kib("VmRSS:") * 1024,
        };
        // SAFETY: `out` vérifié non-nul.
        unsafe { ptr::write_unaligned(out, stats) };
        sb_trace!(
            "xmem",
            "XMemGetWorkingSetStatistics(kind={kind:#x}) -> TRUE ({stats:?})"
        );
        WIN_TRUE
    })
}

extern "win64" fn XMemIsToolsMemAvailable() -> WinBool {
    WIN_FALSE
}

/// `UINT XMemGetWriteWatch(DWORD flags, void* base, SIZE_T size, void** addrs, ULONG_PTR* count, ULONG* gran)`.
/// Renvoie `0` en cas de succès (`UINT::MAX` en cas d'erreur), avec 0 page sale et granularité 4 KiB.
extern "win64" fn XMemGetWriteWatch(
    _flags: u32,
    base_address: *mut c_void,
    region_size: usize,
    _addresses: *mut *mut c_void,
    count: *mut usize,
    granularity: *mut u32,
) -> u32 {
    ffi_guard!(CHANNEL, "XMemGetWriteWatch", u32::MAX, {
        if base_address.is_null() || region_size == 0 || count.is_null() {
            return xmem_fail(ERROR_INVALID_PARAMETER, u32::MAX);
        }
        // SAFETY: `count` vérifié non-nul.
        unsafe { ptr::write_unaligned(count, 0) };
        if !granularity.is_null() {
            // SAFETY: `granularity` vérifié non-nul.
            unsafe { ptr::write_unaligned(granularity, 4096) };
        }
        0
    })
}

/// `UINT XMemResetWriteWatch(void* base, SIZE_T size)` : renvoie `0` en cas de succès.
extern "win64" fn XMemResetWriteWatch(base_address: *mut c_void, region_size: usize) -> u32 {
    ffi_guard!(CHANNEL, "XMemResetWriteWatch", u32::MAX, {
        if base_address.is_null() || region_size == 0 {
            return xmem_fail(ERROR_INVALID_PARAMETER, u32::MAX);
        }
        0
    })
}

// ---------- XboxBvhBuilder.dll : classe C++ `XboxBvhBuilder` (thiscall, rcx = this) ----------
//
// L'objet est alloué par l'appelant (taille inconnue) : aucun octet n'y est écrit, l'état est
// conservé dans une table annexe indexée par `this`. Le backend Vulkan n'active pas
// `VK_KHR_acceleration_structure` : sans raytracing (rt=false), les tailles de prébuild sont
// nulles et les constructions/copies sont des no-op journalisés.

/// `DXGI_ERROR_UNSUPPORTED`.
const DXGI_ERROR_UNSUPPORTED: HResult = 0x887A_0004_u32 as i32;

#[derive(Debug, Clone, Copy)]
struct BvhBuilderState {
    rt: bool,
    morton64: bool,
}

static BVH_BUILDERS: LazyLock<Mutex<HashMap<usize, BvhBuilderState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn bvh_rt(this: *mut c_void) -> bool {
    BVH_BUILDERS
        .lock()
        .get(&(this as usize))
        .is_some_and(|s| s.rt)
}

/// `XboxBvhBuilder::XboxBvhBuilder(ID3D12Device11*, bool)`.
extern "win64" fn XboxBvhBuilder_ctor(
    this: *mut c_void,
    device: *mut c_void,
    flag: u8,
) -> *mut c_void {
    ffi_guard!("bvh", "XboxBvhBuilder::XboxBvhBuilder", this, {
        let rt = crate::d3d12_xs::device_raytracing_available(device).unwrap_or(false);
        if !this.is_null() {
            BVH_BUILDERS.lock().insert(
                this as usize,
                BvhBuilderState {
                    rt,
                    morton64: false,
                },
            );
        }
        sb_info!(
            "bvh",
            "XboxBvhBuilder({this:p}, device={device:p}, flag={flag}) -> rt={rt}"
        );
        this
    })
}

/// `XboxBvhBuilder::~XboxBvhBuilder()`.
extern "win64" fn XboxBvhBuilder_dtor(this: *mut c_void) {
    ffi_guard!("bvh", "XboxBvhBuilder::~XboxBvhBuilder", (), {
        BVH_BUILDERS.lock().remove(&(this as usize));
    })
}

extern "win64" fn XboxBvhBuilder_BuildBatched2X(
    this: *mut c_void,
    _cmd_list: *mut c_void,
    count: u32,
    _descs: *const c_void,
) {
    ffi_guard!(
        "bvh",
        "BuildRaytracingAccelerationStructureBatched2X",
        (),
        {
            sb_debug!(
                "bvh",
                "BuildRaytracingAccelerationStructureBatched2X(count={count}) -> no-op (rt={}, backend AS Vulkan absent)",
                bvh_rt(this)
            );
        }
    )
}

extern "win64" fn XboxBvhBuilder_Copy(
    this: *mut c_void,
    _cmd_list: *mut c_void,
    dest: u64,
    src: u64,
    mode: u32,
) {
    ffi_guard!("bvh", "CopyRaytracingAccelerationStructure", (), {
        sb_debug!(
            "bvh",
            "CopyRaytracingAccelerationStructure({src:#x} -> {dest:#x}, mode={mode}) -> no-op (rt={})",
            bvh_rt(this)
        );
    })
}

extern "win64" fn XboxBvhBuilder_GetPrebuildInfo(
    this: *mut c_void,
    _inputs: *const c_void,
    _stream_desc: *const c_void,
    out_info: *mut D3D12RaytracingPrebuildInfo,
) {
    ffi_guard!(
        "bvh",
        "GetRaytracingAccelerationStructurePrebuildInfo",
        (),
        {
            if out_info.is_null() {
                return;
            }
            // Sans backend AS, renvoyer la taille minimale alignée DXR (256 o) afin que les
            // allocateurs GPU du titre (qui rejettent une taille nulle) puissent réserver un
            // tampon valide pour les no-op BVH.
            // SAFETY: `out_info` vérifié non-nul.
            unsafe {
                *out_info = D3D12RaytracingPrebuildInfo {
                    result_data_max_size: DXR_BVH_MIN_BYTES,
                    scratch_data_size: DXR_BVH_MIN_BYTES,
                    update_scratch_data_size: DXR_BVH_MIN_BYTES,
                };
            }
            sb_debug!(
                "bvh",
                "GetRaytracingAccelerationStructurePrebuildInfo -> {DXR_BVH_MIN_BYTES}o (rt={})",
                bvh_rt(this)
            );
        }
    )
}

extern "win64" fn XboxBvhBuilder_RehydrateBatched2X(
    this: *mut c_void,
    _cmd_list: *mut c_void,
    count: u32,
    _descs: *const c_void,
    _sizes: *const u64,
) -> HResult {
    ffi_guard!(
        "bvh",
        "RehydrateRaytracingAccelerationStructureBatched2X",
        E_INVALIDARG,
        {
            sb_warn!(
                "bvh",
                "RehydrateRaytracingAccelerationStructureBatched2X(count={count}) -> DXGI_ERROR_UNSUPPORTED (rt={})",
                bvh_rt(this)
            );
            DXGI_ERROR_UNSUPPORTED
        }
    )
}

extern "win64" fn XboxBvhBuilder_Set64BitMortonCodes(this: *mut c_void, enable: u8) {
    ffi_guard!("bvh", "Set64BitMortonCodes", (), {
        if let Some(s) = BVH_BUILDERS.lock().get_mut(&(this as usize)) {
            s.morton64 = enable != 0;
        }
    })
}

#[cfg(test)]
mod xmem_bvh_tests {
    use super::*;

    #[test]
    fn physical_pages_double_mapping_is_coherent_and_unmappable() {
        let teb = sb_loader::init_thread_teb(0).is_ok();
        let mut count = 2usize;
        let mut pfns = [0usize; 2];
        assert_eq!(
            XMemAllocatePhysicalPages(0x380, &mut count, pfns.as_mut_ptr()),
            WIN_TRUE
        );
        assert_eq!(count, 2);
        assert_ne!(pfns[0], pfns[1]);
        // Contrat GameOS/AWE : les PFN de pages 64 KiB sont exprimés en pages matérielles 4 KiB
        // (multiples de 16, donc distincts même après tassement `>> 4`).
        assert_eq!(pfns[0] % XMEM_PFN_STRIDE, 0);
        assert_eq!(pfns[1] % XMEM_PFN_STRIDE, 0);
        assert_ne!(pfns[0] >> 4, pfns[1] >> 4);

        let size = 4 * XMEM_PHYSICAL_PAGE_SIZE;
        let a = XMemVirtualAlloc(
            ptr::null_mut(),
            size,
            MEM_RESERVE | XMEM_MEM_64K_PAGES,
            0x1,
            0x04,
        );
        let b = XMemVirtualAlloc(
            ptr::null_mut(),
            size,
            MEM_RESERVE | XMEM_MEM_64K_PAGES,
            0x20,
            0x2004,
        );
        assert!(!a.is_null() && !b.is_null());
        assert_eq!(a as usize % XMEM_PHYSICAL_PAGE_SIZE, 0);

        assert_eq!(XMemMapPhysicalPages(a, 2, pfns.as_ptr()), WIN_TRUE);
        // Même page physique mappée à deux adresses (scatter, ordre inversé).
        let vas = [(b as usize + XMEM_PHYSICAL_PAGE_SIZE) as *mut c_void, b];
        assert_eq!(
            XMemMapPhysicalPagesScatter(vas.as_ptr(), 2, pfns.as_ptr()),
            WIN_TRUE
        );
        // SAFETY: pages mappées en RW ci-dessus.
        unsafe {
            *(a as *mut u32) = 0xDEAD_BEEF;
            *((a as usize + XMEM_PHYSICAL_PAGE_SIZE + 8) as *mut u32) = 0x1234_5678;
            assert_eq!(
                *((b as usize + XMEM_PHYSICAL_PAGE_SIZE) as *const u32),
                0xDEAD_BEEF
            );
            assert_eq!(*((b as usize + 8) as *const u32), 0x1234_5678);
        }

        // Démappage sélectif via PFN 0 dans `page_array` (scatter et contigu).
        let partial = [pfns[0], 0usize];
        assert_eq!(
            XMemMapPhysicalPagesScatter(vas.as_ptr(), 2, partial.as_ptr()),
            WIN_TRUE
        );
        assert!(XMEM_STATE.lock().mappings.contains_key(&(vas[0] as usize)));
        assert!(!XMEM_STATE.lock().mappings.contains_key(&(vas[1] as usize)));
        assert_eq!(XMemMapPhysicalPages(a, 2, partial.as_ptr()), WIN_TRUE);
        assert!(XMEM_STATE.lock().mappings.contains_key(&(a as usize)));
        assert!(
            !XMEM_STATE
                .lock()
                .mappings
                .contains_key(&(a as usize + XMEM_PHYSICAL_PAGE_SIZE))
        );

        // Démappage (page_array NULL) puis erreurs propres.
        assert_eq!(XMemMapPhysicalPages(a, 2, ptr::null()), WIN_TRUE);
        let bogus = [0xFFFF_FFFFusize];
        assert_eq!(XMemMapPhysicalPages(a, 1, bogus.as_ptr()), WIN_FALSE);
        if teb {
            assert_eq!(sb_loader::last_error(), ERROR_INVALID_PARAMETER);
        }
        let mut outside = 0u64;
        assert_eq!(
            XMemMapPhysicalPages((&raw mut outside).cast(), 1, pfns.as_ptr()),
            WIN_FALSE
        );

        assert_eq!(XMemFreePhysicalPages(2, pfns.as_ptr()), WIN_TRUE);
        assert_eq!(XMemFreePhysicalPages(2, pfns.as_ptr()), WIN_FALSE);
        assert!(
            XMEM_STATE
                .lock()
                .mappings
                .values()
                .all(|p| !pfns.contains(p))
        );
    }

    #[test]
    fn virtual_alloc_commit_large_pages_and_virtual_query() {
        let teb = sb_loader::init_thread_teb(0).is_ok();
        let p = XMemVirtualAlloc(
            ptr::null_mut(),
            100,
            MEM_COMMIT | MEM_RESERVE | MEM_LARGE_PAGES | 0x4000,
            0x100,
            0x04 | 0x2000 | 0x400,
        );
        assert!(!p.is_null());
        assert_eq!(p as usize % XMEM_LARGE_PAGE_SIZE, 0);
        // SAFETY: mémoire engagée RW.
        unsafe {
            *(p as *mut u64) = 42;
            assert_eq!(*(p as *const u64), 42);
        }
        // Cohérence avec kernel32!VirtualQuery (via la table d'exports réelle).
        let vq = crate::kernel32::exports()["VirtualQuery"];
        // SAFETY: adresse d'une fonction `extern "win64"` (PCVOID, PMEMORY_BASIC_INFORMATION, SIZE_T).
        let vq: extern "win64" fn(*const c_void, *mut u8, usize) -> usize =
            unsafe { core::mem::transmute(vq) };
        let mut mbi = [0u8; 48];
        assert_eq!(vq(p, mbi.as_mut_ptr(), mbi.len()), 48);
        let base = u64::from_le_bytes(mbi[0..8].try_into().expect("8 octets"));
        if base != 0 {
            assert_eq!(base, p as u64);
            let state = u32::from_le_bytes(mbi[32..36].try_into().expect("4 octets"));
            assert_eq!(state, MEM_COMMIT);
        }

        // Placeholder : réserve large, scission, puis remplacement à l'adresse exacte (grandes pages).
        let big = XMemVirtualAlloc(
            ptr::null_mut(),
            8 << 20,
            MEM_RESERVE | 0x0040_0000,
            0x7,
            0x04,
        );
        assert!(!big.is_null());
        let part = (big as usize + 0x10000) as *mut c_void;
        let repl = XMemVirtualAlloc(
            part,
            0x20000,
            MEM_RESERVE | MEM_REPLACE_PLACEHOLDER | MEM_LARGE_PAGES | 0x0040_0000,
            0x27,
            0x04,
        );
        assert_eq!(repl, part);
        // Hors de toute réservation : refusé.
        assert!(
            XMemVirtualAlloc(
                0x10_0000_0000usize as *mut c_void,
                0x10000,
                MEM_RESERVE | MEM_REPLACE_PLACEHOLDER,
                0x7,
                0x04
            )
            .is_null()
        );

        // Réserve puis commit partiel.
        let r = XMemVirtualAlloc(ptr::null_mut(), 1 << 20, MEM_RESERVE, 0x2, 0x01);
        assert!(!r.is_null());
        let c = XMemVirtualAlloc(r, 4096, MEM_COMMIT, 0x2, 0x04);
        assert_eq!(c, r);
        // SAFETY: page engagée RW.
        unsafe { *(c as *mut u8) = 7 };

        // Paramètres invalides.
        assert!(XMemVirtualAlloc(ptr::null_mut(), 0, MEM_COMMIT, 1, 0x04).is_null());
        assert!(XMemVirtualAlloc(ptr::null_mut(), 4096, MEM_COMMIT, 1, 0x03).is_null());
        let mut local = 0u64;
        assert!(XMemVirtualAlloc((&raw mut local).cast(), 8, MEM_COMMIT, 1, 0x04).is_null());
        if teb {
            assert_eq!(sb_loader::last_error(), ERROR_INVALID_ADDRESS);
        }
    }

    #[test]
    fn stats_tools_and_transfer() {
        let mut s = XMemWorkingSetStatistics::default();
        assert_eq!(XMemGetWorkingSetStatistics(0x2000_0001, &mut s), WIN_TRUE);
        assert!(s.title_memory_limit_bytes >= 1024 * 1024 * 1024);
        assert!(s.current_working_set_bytes > 0);
        assert_eq!(
            XMemGetWorkingSetStatistics(0x2000_0001, ptr::null_mut()),
            WIN_FALSE
        );
        assert_eq!(XMemIsToolsMemAvailable(), WIN_FALSE);
        assert_eq!(XMemTransferMemory(1, 16 << 20), WIN_TRUE);
        assert_eq!(XMemTransferMemory(1, 0), WIN_FALSE);
        let mut dummy = 0u64;
        let mut count = 4usize;
        let mut gran = 0u32;
        assert_eq!(
            XMemGetWriteWatch(
                0,
                (&raw mut dummy).cast(),
                4096,
                ptr::null_mut(),
                &mut count,
                &mut gran
            ),
            0
        );
        assert_eq!(count, 0);
        assert_eq!(gran, 4096);
        assert_eq!(XMemResetWriteWatch((&raw mut dummy).cast(), 4096), 0);
        let ex = xmem_exports();
        for n in [
            "XMemAlloc",
            "XMemAllocDefault",
            "XMemFree",
            "XMemFreeDefault",
            "XMemAllocatePhysicalPages",
            "XMemFreePhysicalPages",
            "XMemMapPhysicalPages",
            "XMemMapPhysicalPagesScatter",
            "XMemTransferMemory",
            "XMemVirtualAlloc",
            "XMemGetWorkingSetStatistics",
            "XMemIsToolsMemAvailable",
            "XMemGetWriteWatch",
            "XMemResetWriteWatch",
        ] {
            assert!(ex.contains_key(n), "{n}");
        }
        // `XMemAllocDefault`/`XMemFreeDefault` doivent être distincts de `XMemAlloc`/`XMemFree`
        // pour que les hooks `__XMemAllocationHooks__` puissent déléguer sans récursion infinie.
        assert_ne!(ex["XMemAlloc"], ex["XMemAllocDefault"]);
        assert_ne!(ex["XMemFree"], ex["XMemFreeDefault"]);
        let p = XMemAllocDefault(4096, 1 << 14);
        assert!(!p.is_null());
        XMemFreeDefault(p, 0);
    }

    #[test]
    fn bvh_builder_without_rt_reports_zero_sizes() {
        let mut storage = [0u64; 16];
        let this = storage.as_mut_ptr().cast::<c_void>();
        let mut fake_device = 0usize;
        assert_eq!(
            XboxBvhBuilder_ctor(this, (&raw mut fake_device).cast(), 1),
            this
        );
        assert_eq!(storage, [0u64; 16], "l'objet de l'appelant n'est pas écrit");
        let mut info = D3D12RaytracingPrebuildInfo {
            result_data_max_size: 1,
            scratch_data_size: 1,
            update_scratch_data_size: 1,
        };
        XboxBvhBuilder_GetPrebuildInfo(this, ptr::null(), ptr::null(), &mut info);
        assert_eq!(
            (
                info.result_data_max_size,
                info.scratch_data_size,
                info.update_scratch_data_size
            ),
            (DXR_BVH_MIN_BYTES, DXR_BVH_MIN_BYTES, DXR_BVH_MIN_BYTES)
        );
        XboxBvhBuilder_Set64BitMortonCodes(this, 1);
        assert!(BVH_BUILDERS.lock()[&(this as usize)].morton64);
        XboxBvhBuilder_BuildBatched2X(this, ptr::null_mut(), 1, ptr::null());
        XboxBvhBuilder_Copy(this, ptr::null_mut(), 0x1000, 0x2000, 0);
        assert_eq!(
            XboxBvhBuilder_RehydrateBatched2X(this, ptr::null_mut(), 1, ptr::null(), ptr::null()),
            DXGI_ERROR_UNSUPPORTED
        );
        XboxBvhBuilder_dtor(this);
        assert!(!BVH_BUILDERS.lock().contains_key(&(this as usize)));
        let ex = bvh_exports();
        assert_eq!(ex.len(), 10);
        assert!(ex.contains_key("??0XboxBvhBuilder@@QEAA@PEAUID3D12Device11@@_N@Z"));
    }
}

#[cfg(test)]
mod gameinput_tests {
    use super::*;

    extern "win64" fn dummy_reading_callback(
        _token: u64,
        _context: *mut c_void,
        _reading: *mut c_void,
        _overrun: u8,
    ) {
    }

    static DEVICE_CALLBACK_HITS: AtomicUsize = AtomicUsize::new(0);
    static DEVICE_CALLBACK_STATUS: AtomicU64 = AtomicU64::new(0);
    static DEVICE_CALLBACK_DEVICE: AtomicUsize = AtomicUsize::new(0);

    extern "win64" fn dummy_device_callback(
        _token: u64,
        _context: *mut c_void,
        device: *mut c_void,
        _timestamp: u64,
        current: u32,
        previous: u32,
    ) {
        DEVICE_CALLBACK_HITS.fetch_add(1, Ordering::SeqCst);
        DEVICE_CALLBACK_STATUS.store(u64::from(current | (previous << 16)), Ordering::SeqCst);
        DEVICE_CALLBACK_DEVICE.store(device as usize, Ordering::SeqCst);
    }

    /// L'énumération livre l'appareil déjà présent (sans cela, le titre ne
    /// démarre jamais sa boucle d'entrée). Le HLE retarde la livraison pour ne
    /// pas perturber le boot ; le test force ce délai à zéro.
    #[test]
    fn device_callback_reports_existing_devices() {
        static ENV_LOCK: Mutex<()> = Mutex::new(());
        let _guard = ENV_LOCK.lock();
        let old_delay = std::env::var_os("SB_GI_DEVICE_DELAY_MS");
        // SAFETY: test sérialisé par `ENV_LOCK` ; aucun autre test ne lit cette variable.
        unsafe { std::env::set_var("SB_GI_DEVICE_DELAY_MS", "0") };
        for kind in [GAMEINPUT_KIND_GAMEPAD, GAMEINPUT_KIND_KEYBOARD] {
            let before = DEVICE_CALLBACK_HITS.load(Ordering::SeqCst);
            let mut token = 0u64;
            let hr = gi_register_device_callback(
                ptr::null_mut(),
                ptr::null_mut(),
                kind,
                GAMEINPUT_DEVICE_CONNECTED,
                2, // BlockingEnumeration
                ptr::null_mut(),
                dummy_device_callback as *const () as usize,
                &mut token,
            );
            assert_eq!(hr, S_OK);
            assert_ne!(token, 0);
            assert_eq!(DEVICE_CALLBACK_HITS.load(Ordering::SeqCst), before + 1);
            assert_eq!(
                DEVICE_CALLBACK_STATUS.load(Ordering::SeqCst) as u32 & 0xFFFF,
                GAMEINPUT_DEVICE_CONNECTED
            );
            assert_ne!(DEVICE_CALLBACK_DEVICE.load(Ordering::SeqCst), 0);
        }
        // SAFETY: restaure la variable d'environnement du processus.
        unsafe {
            match old_delay {
                Some(v) => std::env::set_var("SB_GI_DEVICE_DELAY_MS", v),
                None => std::env::remove_var("SB_GI_DEVICE_DELAY_MS"),
            }
        }
        // Aucune énumération demandée : pas de rappel.
        let before = DEVICE_CALLBACK_HITS.load(Ordering::SeqCst);
        let mut token = 0u64;
        assert_eq!(
            gi_register_device_callback(
                ptr::null_mut(),
                ptr::null_mut(),
                GAMEINPUT_KIND_GAMEPAD,
                GAMEINPUT_DEVICE_CONNECTED,
                0,
                ptr::null_mut(),
                dummy_device_callback as *const () as usize,
                &mut token,
            ),
            S_OK
        );
        assert_eq!(DEVICE_CALLBACK_HITS.load(Ordering::SeqCst), before);
    }

    /// La disposition ABI de `GameInputGamepadState` doit suivre `GameInput.h` (28 octets).
    #[test]
    fn gamepad_state_layout_matches_gameinput_h() {
        assert_eq!(size_of::<GameInputGamepadState>(), 28);
        assert_eq!(core::mem::offset_of!(GameInputGamepadState, buttons), 0);
        assert_eq!(
            core::mem::offset_of!(GameInputGamepadState, right_thumbstick_y),
            24
        );
    }

    /// Régression des numéros de slot de `IGameInputReading` (en-tête `GameInput.h`) :
    /// `GetTimestamp` est au slot 5 et `GetGamepadState` au slot 22 (et non 4 / 14).
    #[test]
    fn reading_vtbl_slots_are_correct() {
        assert_eq!(
            GI_READING_VTBL.slots[3].0,
            gi_reading_get_kind as *const c_void
        );
        assert_eq!(
            GI_READING_VTBL.slots[5].0,
            gi_reading_get_timestamp as *const c_void
        );
        assert_eq!(
            GI_READING_VTBL.slots[6].0,
            gi_reading_get_device as *const c_void
        );
        assert_eq!(
            GI_READING_VTBL.slots[22].0,
            gi_reading_get_gamepad_state as *const c_void
        );
    }

    /// Régression des numéros de slot de `IGameInput` (en-tête `GameInput.h`).
    #[test]
    fn gameinput_vtbl_slots_are_correct() {
        assert_eq!(
            GI_VTBL.slots[3].0,
            gi_get_current_timestamp as *const c_void
        );
        assert_eq!(GI_VTBL.slots[4].0, gi_get_current_reading as *const c_void);
        assert_eq!(GI_VTBL.slots[5].0, gi_get_next_reading as *const c_void);
        assert_eq!(
            GI_VTBL.slots[8].0,
            gi_register_reading_callback as *const c_void
        );
        assert_eq!(GI_VTBL.slots[12].0, gi_stop_callback as *const c_void);
        assert_eq!(GI_VTBL.slots[13].0, gi_unregister_callback as *const c_void);
        assert_eq!(GI_VTBL.slots[14].0, gi_create_dispatcher as *const c_void);
        assert_eq!(GI_VTBL.slots[21].0, gi_set_focus_policy as *const c_void);
    }

    /// `GetNextReading` et `GetPreviousReading` doivent renvoyer `GAMEINPUT_E_READING_NOT_FOUND`
    /// afin d'éviter toute boucle infinie `while (SUCCEEDED(GetNextReading(...)))`.
    #[test]
    fn gameinput_next_and_prev_reading_return_not_found() {
        let mut out = 0x1234usize as *mut c_void;
        let hr = gi_get_next_reading(
            ptr::null_mut(),
            ptr::null_mut(),
            GAMEINPUT_KIND_GAMEPAD,
            ptr::null_mut(),
            &mut out,
        );
        assert_eq!(hr, GAMEINPUT_E_READING_NOT_FOUND);
        assert!(out.is_null());

        let mut out = 0x5678usize as *mut c_void;
        let hr = gi_get_previous_reading(
            ptr::null_mut(),
            ptr::null_mut(),
            GAMEINPUT_KIND_GAMEPAD,
            ptr::null_mut(),
            &mut out,
        );
        assert_eq!(hr, GAMEINPUT_E_READING_NOT_FOUND);
        assert!(out.is_null());
    }

    /// Une lecture clavier expose le bon kind, le bon device et `GetKeyState`.
    #[test]
    fn keyboard_reading_kind_device_and_keys() {
        let r = gi_poll_reading_kind(GAMEINPUT_KIND_KEYBOARD) as *mut GameInputReadingObject;
        assert!(!r.is_null());
        assert_ne!(gi_reading_get_kind(r) & GAMEINPUT_KIND_KEYBOARD, 0);
        assert_ne!(gi_reading_get_kind(r) & GAMEINPUT_KIND_GAMEPAD, 0);
        let mut dev = ptr::null_mut();
        gi_reading_get_device(r, &mut dev);
        assert_eq!(dev as usize, shared_keyboard_device() as usize);
        let mut keys = [GameInputKeyState::default(); 8];
        let n = gi_reading_get_key_state(r, 8, keys.as_mut_ptr());
        assert!(n <= 8);
        let mut pad = GameInputGamepadState::default();
        assert_eq!(gi_reading_get_gamepad_state(r, &mut pad), 1);
        // La lecture manette garde le device manette.
        let g = gi_poll_reading_kind(GAMEINPUT_KIND_GAMEPAD) as *mut GameInputReadingObject;
        assert_eq!(gi_reading_get_kind(g), GAMEINPUT_KIND_GAMEPAD);
        gi_reading_get_device(g, &mut dev);
        assert_eq!(dev as usize, shared_gameinput_device() as usize);
    }

    /// Une lecture construite depuis un instantané doit restituer l'état (kind, boutons, axes).
    #[test]
    fn reading_roundtrip_preserves_state() {
        let snap = GamepadSnapshot {
            connected: true,
            buttons_mask: 0x0400, // LeftShoulder (régression de la collision DPad)
            left_trigger: 0.5,
            right_trigger: 0.25,
            left_thumb_x: -0.5,
            left_thumb_y: 0.75,
            right_thumb_x: 0.1,
            right_thumb_y: -0.9,
        };
        let reading = gi_build_reading(snap);
        assert_eq!(gi_reading_get_kind(reading.cast()), GAMEINPUT_KIND_GAMEPAD);
        let mut state = GameInputGamepadState::default();
        assert_eq!(gi_reading_get_gamepad_state(reading.cast(), &mut state), 1);
        assert_eq!(state.buttons, 0x0400);
        assert!((state.left_trigger - 0.5).abs() < 1e-6);
        assert!((state.right_thumbstick_y - (-0.9)).abs() < 1e-6);
    }

    /// `RegisterReadingCallback` → jeton, `UnregisterCallback` → retrait, sans device requis.
    #[test]
    fn reading_callback_register_and_unregister() {
        let mut token = 0u64;
        let hr = gi_register_reading_callback(
            ptr::null_mut(),
            ptr::null_mut(),
            GAMEINPUT_KIND_GAMEPAD,
            0.0,
            ptr::null_mut(),
            dummy_reading_callback as *const () as usize,
            &mut token,
        );
        assert_eq!(hr, S_OK);
        assert_ne!(token, 0);
        assert_eq!(gi_unregister_callback(ptr::null_mut(), token, 0), 1);
        assert_eq!(gi_unregister_callback(ptr::null_mut(), token, 0), 0);
        // Callback NULL : rejeté.
        assert_eq!(
            gi_register_reading_callback(
                ptr::null_mut(),
                ptr::null_mut(),
                GAMEINPUT_KIND_GAMEPAD,
                0.0,
                ptr::null_mut(),
                0,
                &mut token,
            ),
            E_INVALIDARG
        );
    }
}
