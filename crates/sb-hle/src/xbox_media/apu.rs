//! Audio matériel Xbox (Scarlett) émulé en logiciel : `acphal` (HAL ACP + tas APU),
//! `xapu` (file de commandes APU) et `chad` (DSP audio `XDsp*`).
//!
//! Aucune puce APU/SHAPE n'existe sur l'hôte. L'émulation fournit :
//! - un tas APU en mémoire hôte (mmap `MAP_32BIT` quand possible) avec mappage **identité**
//!   adresse APU (32 bits) ↔ adresse virtuelle ; à défaut un mappage linéaire bijectif ;
//! - une table de traduction bidirectionnelle APU 32 bits ↔ pointeur CPU pour les buffers
//!   hors tas validés par `ApuIsVirtualAddressValid` (plage APU `0xC000_0000..`) ;
//! - un bloc de contextes SHAPE zéro-initialisé (le matériel ne le traitera jamais) ;
//! - des files de commandes complétées immédiatement par un résultat « succès sans traitement ».
//!
//! Signatures : `acphal.h`/`apu.h` GDK ne sont pas publics dans le détail ; les signatures
//! ci-dessous sont **déduites** des sites d'appel observés (faits d'ABI mesurés, aucun code
//! tiers repris) :
//! - `HRESULT AcpHalCreate(void** out, UINT32 /*0*/)` — `*out` = interface `IAcpHal`
//!   non dérivée d'`IUnknown` (slots 0..5 : `Connect`, `Disconnect`, `SubmitCommand`,
//!   `GetNumMessages`, `PopMessage`, `Release`).
//! - `HRESULT AcpHalAllocateShapeContexts(AcpShapeContexts* ctx)` — lit les 6 compteurs de
//!   contextes (`+0x00..+0x14`) et remplit les 6 tableaux alignés 128 octets (`+0x18..+0x40`).
//! - `HRESULT AcpHalReleaseShapeContexts(void)` — libère les blocs SHAPE alloués.
//! - `HRESULT ApuCreateHeap(UINT32 cachedSize, UINT32 nonCachedSize)`.
//! - `HRESULT ApuAlloc(void** va, APU_ADDRESS* pa /*NULL vu*/, UINT32 size, UINT32 align)`.
//! - `HRESULT ApuFree(void* va)`.
//! - `BOOL ApuIsVirtualAddressValid(const void* va, UINT32 size)` (octet booléen lu).
//! - `APU_ADDRESS ApuMapVirtualAddress(const void* va, UINT32 size)` / `void* ApuMapApuAddress(APU_ADDRESS)`.
//! - `HRESULT XApuConnect(const void* cfg1, const void* cfg2, HANDLE* outHandle)`,
//!   `HRESULT XApuDisconnect(HANDLE)`,
//!   `HRESULT XApuEnqueueCommand(HANDLE, const void* cmd, UINT32 flags)`,
//!   `HRESULT XApuDequeueResult(HANDLE, XApuResult* out)` (négatif = aucun résultat),
//!   `UINT32 XApuGetResultCount(HANDLE)`.
//! - `HRESULT XDspActivate(...)`, `HRESULT XDspDeactivate(...)`,
//!   `HRESULT XDspConnectWithMaximumStreamLimit(void* ringBuf, UINT32 ringSize, UINT32 streamLimit, UINT32 maxStreams, UINT32 flags, HANDLE* outHandle)`,
//!   `HRESULT XDspDisconnect(HANDLE)`, `HRESULT XDspSubmitCommand(HANDLE, const void* cmd)`.

#![allow(non_snake_case)]

use core::ffi::c_void;
use core::mem::offset_of;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use parking_lot::Mutex;
use sb_common::abi::{
    E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, HResult, S_OK, WIN_FALSE, WIN_TRUE, WinBool,
};
use sb_common::{ffi_guard, sb_debug, sb_fixme};

use super::plausible_ptr;

const CHANNEL: &str = "xbox_apu";

/// `HRESULT_FROM_WIN32(ERROR_INVALID_STATE)` — appel hors séquence (tas absent, DSP inactif).
pub const E_NOT_VALID_STATE: HResult = 0x8007_139F_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_ALREADY_INITIALIZED)`.
pub const E_ALREADY_INITIALIZED: HResult = 0x8007_04DF_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_INVALID_HANDLE)`.
pub const E_HANDLE: HResult = 0x8007_0006_u32 as i32;
/// `E_PENDING` — file de résultats vide.
pub const E_PENDING: HResult = 0x8000_000A_u32 as i32;

// ==================== Tas APU + table de traduction ====================

const MAX_HEAP: u64 = 0x8000_0000;
const XLATE_APU_BASE: u32 = 0xC000_0000;
const PAGE: usize = 0x1000;

struct ApuHeap {
    base: usize,
    size: usize,
    apu_base: u32,
    /// offset -> taille.
    allocs: BTreeMap<usize, usize>,
}

impl ApuHeap {
    fn to_apu(&self, va: usize) -> Option<u32> {
        (va >= self.base && va < self.base + self.size)
            .then(|| self.apu_base.wrapping_add((va - self.base) as u32))
    }

    fn to_va(&self, apu: u32) -> Option<usize> {
        let off = apu.checked_sub(self.apu_base)? as usize;
        (off < self.size).then_some(self.base + off)
    }

    fn block_of(&self, va: usize) -> Option<(usize, usize)> {
        let off = va.checked_sub(self.base)?;
        self.allocs
            .range(..=off)
            .next_back()
            .filter(|&(&o, &l)| off < o + l)
            .map(|(&o, &l)| (self.base + o, l))
    }

    fn alloc(&mut self, size: usize, align: usize) -> Option<usize> {
        let mut cursor = 0usize;
        let mut found = None;
        for (&off, &len) in &self.allocs {
            let start = (self.base + cursor).next_multiple_of(align) - self.base;
            if start + size <= off {
                found = Some(start);
                break;
            }
            cursor = cursor.max(off + len);
        }
        let off = match found {
            Some(o) => o,
            None => {
                let start = (self.base + cursor).next_multiple_of(align) - self.base;
                if start.checked_add(size)? > self.size {
                    return None;
                }
                start
            }
        };
        self.allocs.insert(off, size);
        // SAFETY: `[base+off, base+off+size)` est inclus dans la région mmap du tas.
        unsafe { core::ptr::write_bytes((self.base + off) as *mut u8, 0, size) };
        Some(self.base + off)
    }
}

/// Traductions hors tas : va_page_start -> (pages_len, apu_page_start).
#[derive(Default)]
struct Xlate {
    by_va: BTreeMap<usize, (usize, u32)>,
    by_apu: BTreeMap<u32, (usize, usize)>,
    cursor: u32,
}

impl Xlate {
    fn lookup_va(&self, va: usize) -> Option<u32> {
        let (&start, &(len, apu)) = self.by_va.range(..=va).next_back()?;
        (va < start + len).then(|| apu + (va - start) as u32)
    }

    fn lookup_apu(&self, apu: u32) -> Option<usize> {
        let (&start, &(len, va)) = self.by_apu.range(..=apu).next_back()?;
        ((apu - start) as usize)
            .lt(&len)
            .then(|| va + (apu - start) as usize)
    }

    fn map(&mut self, va: usize, size: usize) -> Option<u32> {
        if let Some(apu) = self.lookup_va(va)
            && self.lookup_va(va + size.max(1) - 1) == Some(apu + (size.max(1) - 1) as u32)
        {
            return Some(apu);
        }
        let start = va & !(PAGE - 1);
        let len = (va + size.max(1)).next_multiple_of(PAGE) - start;
        let cursor = if self.cursor == 0 {
            XLATE_APU_BASE
        } else {
            self.cursor
        };
        let end = u64::from(cursor) + len as u64;
        if end > u64::from(u32::MAX) {
            return None;
        }
        self.cursor = end as u32;
        self.by_va.insert(start, (len, cursor));
        self.by_apu.insert(cursor, (len, start));
        Some(cursor + (va - start) as u32)
    }
}

static HEAP: Mutex<Option<ApuHeap>> = Mutex::new(None);
static XLATE: LazyLock<Mutex<Xlate>> = LazyLock::new(|| Mutex::new(Xlate::default()));

fn map_heap(size: usize) -> Option<(usize, u32)> {
    let prot = libc::PROT_READ | libc::PROT_WRITE;
    let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
    // SAFETY: mmap anonyme sans adresse imposée.
    let p = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            size,
            prot,
            flags | libc::MAP_32BIT,
            -1,
            0,
        )
    };
    if p != libc::MAP_FAILED && (p as usize) + size < XLATE_APU_BASE as usize {
        return Some((p as usize, p as usize as u32));
    }
    if p != libc::MAP_FAILED {
        // SAFETY: région mmap ci-dessus, non utilisée.
        unsafe { libc::munmap(p, size) };
    }
    // SAFETY: mmap anonyme sans adresse imposée.
    let p = unsafe { libc::mmap(core::ptr::null_mut(), size, prot, flags, -1, 0) };
    if p == libc::MAP_FAILED {
        return None;
    }
    // Mappage linéaire bijectif (identité impossible au-delà de 4 Gio).
    Some((p as usize, 0x1000_0000))
}

/// Vérifie que `[va, va+size)` est intégralement mappé dans l'espace hôte (`mincore`).
fn host_range_mapped(va: usize, size: usize) -> bool {
    if !plausible_ptr(va as *const u8) {
        return false;
    }
    let start = va & !(PAGE - 1);
    let Some(end) = va.checked_add(size.max(1)) else {
        return false;
    };
    let len = end.next_multiple_of(PAGE) - start;
    let mut vec = vec![0u8; len / PAGE];
    // SAFETY: `mincore` ne lit ni n'écrit la plage ; `vec` couvre len/PAGE pages.
    unsafe { libc::mincore(start as *mut c_void, len, vec.as_mut_ptr()) == 0 }
}

pub(crate) extern "win64" fn ApuCreateHeap(first: u32, size: u32) -> HResult {
    ffi_guard!(CHANNEL, "ApuCreateHeap", E_OUTOFMEMORY, {
        // Premier argument de sémantique incertaine (taille « cached » probable) : compté
        // seulement s'il a l'allure d'une taille raisonnable.
        let extra = if u64::from(first) < MAX_HEAP / 2 {
            u64::from(first)
        } else {
            0
        };
        let total = u64::from(size) + extra;
        if size == 0 || total > MAX_HEAP {
            return E_INVALIDARG;
        }
        let mut heap = HEAP.lock();
        if heap.is_some() {
            return E_ALREADY_INITIALIZED;
        }
        let size = (total as usize).next_multiple_of(0x1_0000);
        let Some((base, apu_base)) = map_heap(size) else {
            return E_OUTOFMEMORY;
        };
        sb_debug!(
            CHANNEL,
            "ApuCreateHeap {size:#x} octets @ {base:#x} (APU {apu_base:#x})"
        );
        *heap = Some(ApuHeap {
            base,
            size,
            apu_base,
            allocs: BTreeMap::new(),
        });
        S_OK
    })
}

pub(crate) extern "win64" fn ApuAlloc(
    va: *mut *mut c_void,
    pa: *mut u32,
    size: u32,
    alignment: u32,
) -> HResult {
    ffi_guard!(CHANNEL, "ApuAlloc", E_OUTOFMEMORY, {
        if va.is_null() {
            return E_POINTER;
        }
        // SAFETY: `va` vérifié non-nul.
        unsafe { *va = core::ptr::null_mut() };
        let align = if alignment == 0 { 4 } else { alignment } as usize;
        if size == 0 || !align.is_power_of_two() {
            return E_INVALIDARG;
        }
        let mut guard = HEAP.lock();
        let Some(heap) = guard.as_mut() else {
            return E_NOT_VALID_STATE;
        };
        let Some(addr) = heap.alloc(size as usize, align) else {
            return E_OUTOFMEMORY;
        };
        let apu = heap.to_apu(addr).unwrap_or(0);
        // SAFETY: `va` vérifié non-nul ; `pa` optionnel vérifié.
        unsafe {
            *va = addr as *mut c_void;
            if !pa.is_null() {
                *pa = apu;
            }
        }
        S_OK
    })
}

pub(crate) extern "win64" fn ApuFree(va: *mut c_void) -> HResult {
    ffi_guard!(CHANNEL, "ApuFree", E_INVALIDARG, {
        let mut guard = HEAP.lock();
        let Some(heap) = guard.as_mut() else {
            return E_NOT_VALID_STATE;
        };
        let addr = va as usize;
        if addr < heap.base || heap.allocs.remove(&(addr - heap.base)).is_none() {
            return E_INVALIDARG;
        }
        S_OK
    })
}

/// Valide une plage : bloc du tas APU contenant toute la plage, ou mémoire hôte mappée
/// (rendue adressable par l'APU émulée via la table de traduction).
fn range_valid(va: usize, size: usize) -> bool {
    if let Some(heap) = HEAP.lock().as_ref()
        && heap.to_apu(va).is_some()
    {
        return heap
            .block_of(va)
            .is_some_and(|(s, l)| va + size.max(1) <= s + l);
    }
    host_range_mapped(va, size)
}

pub(crate) extern "win64" fn ApuIsVirtualAddressValid(va: *const c_void, size: u32) -> WinBool {
    ffi_guard!(CHANNEL, "ApuIsVirtualAddressValid", WIN_FALSE, {
        if range_valid(va as usize, size as usize) {
            WIN_TRUE
        } else {
            WIN_FALSE
        }
    })
}

pub(crate) extern "win64" fn ApuMapVirtualAddress(va: *const c_void, size: u32) -> u32 {
    ffi_guard!(CHANNEL, "ApuMapVirtualAddress", 0, {
        let addr = va as usize;
        if let Some(apu) = HEAP.lock().as_ref().and_then(|h| h.to_apu(addr)) {
            return apu;
        }
        if !host_range_mapped(addr, size as usize) {
            return 0;
        }
        XLATE.lock().map(addr, size as usize).unwrap_or(0)
    })
}

pub(crate) extern "win64" fn ApuMapApuAddress(apu: u32) -> *mut c_void {
    ffi_guard!(CHANNEL, "ApuMapApuAddress", core::ptr::null_mut(), {
        let va = if apu >= XLATE_APU_BASE {
            XLATE.lock().lookup_apu(apu)
        } else {
            HEAP.lock().as_ref().and_then(|h| h.to_va(apu))
        };
        va.map_or(core::ptr::null_mut(), |v| v as *mut c_void)
    })
}

// ==================== AcpHal ====================

/// Ligne de cache de 128 octets (alignement des contextes SHAPE).
#[repr(C, align(128))]
#[derive(Clone, Copy)]
struct CacheLine([u8; 128]);

const _: () = assert!(size_of::<CacheLine>() == 128 && align_of::<CacheLine>() == 128);

/// Structure `ACP_SHAPE_CONTEXTS` passée à `AcpHalAllocateShapeContexts` (`acphal.h`) :
/// - `+0x00..+0x14` : nombres de contextes demandés (SRC, EQ/Comp, Filt/Vol, DMA, XMA, PCM) ;
/// - `+0x18..+0x40` : pointeurs remplis vers les tableaux de contextes (alignés 128 octets).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AcpShapeContexts {
    pub num_src_contexts: u32,
    pub num_eq_comp_contexts: u32,
    pub num_filt_vol_contexts: u32,
    pub num_dma_contexts: u32,
    pub num_xma_contexts: u32,
    pub num_pcm_contexts: u32,
    pub src_context_array: *mut c_void,
    pub eq_comp_context_array: *mut c_void,
    pub filt_vol_context_array: *mut c_void,
    pub dma_context_array: *mut c_void,
    pub xma_context_array: *mut c_void,
    pub pcm_context_array: *mut c_void,
}

impl Default for AcpShapeContexts {
    fn default() -> Self {
        Self {
            num_src_contexts: 0,
            num_eq_comp_contexts: 0,
            num_filt_vol_contexts: 0,
            num_dma_contexts: 0,
            num_xma_contexts: 0,
            num_pcm_contexts: 0,
            src_context_array: core::ptr::null_mut(),
            eq_comp_context_array: core::ptr::null_mut(),
            filt_vol_context_array: core::ptr::null_mut(),
            dma_context_array: core::ptr::null_mut(),
            xma_context_array: core::ptr::null_mut(),
            pcm_context_array: core::ptr::null_mut(),
        }
    }
}

const _: () = {
    assert!(size_of::<AcpShapeContexts>() == 0x48);
    assert!(offset_of!(AcpShapeContexts, num_xma_contexts) == 0x10);
    assert!(offset_of!(AcpShapeContexts, src_context_array) == 0x18);
    assert!(offset_of!(AcpShapeContexts, xma_context_array) == 0x38);
    assert!(offset_of!(AcpShapeContexts, pcm_context_array) == 0x40);
};

/// Blocs de contextes SHAPE vivants (stockage aligné sur 128 octets).
static SHAPE_BLOCKS: LazyLock<Mutex<Vec<Box<[CacheLine]>>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

fn alloc_shape_array(count: u32, blocks: &mut Vec<Box<[CacheLine]>>) -> *mut c_void {
    if count == 0 {
        return core::ptr::null_mut();
    }
    // 128 octets par contexte (suffisant pour les contextes XMA de 64 o et les autres contextes SHAPE).
    let lines = (count as usize).min(65_536);
    let mut block = vec![CacheLine([0; 128]); lines].into_boxed_slice();
    let p = block.as_mut_ptr().cast::<c_void>();
    blocks.push(block);
    p
}

pub(crate) extern "win64" fn AcpHalAllocateShapeContexts(
    contexts: *mut AcpShapeContexts,
) -> HResult {
    ffi_guard!(CHANNEL, "AcpHalAllocateShapeContexts", E_OUTOFMEMORY, {
        if !plausible_ptr(contexts) {
            return E_POINTER;
        }
        // SAFETY: `contexts` vérifié comme pointeur lisible/inscriptible vers `AcpShapeContexts`.
        let ctx = unsafe { &mut *contexts };
        let mut blocks = SHAPE_BLOCKS.lock();
        ctx.src_context_array = alloc_shape_array(ctx.num_src_contexts, &mut blocks);
        ctx.eq_comp_context_array = alloc_shape_array(ctx.num_eq_comp_contexts, &mut blocks);
        ctx.filt_vol_context_array = alloc_shape_array(ctx.num_filt_vol_contexts, &mut blocks);
        ctx.dma_context_array = alloc_shape_array(ctx.num_dma_contexts, &mut blocks);
        ctx.xma_context_array = alloc_shape_array(ctx.num_xma_contexts, &mut blocks);
        ctx.pcm_context_array = alloc_shape_array(ctx.num_pcm_contexts, &mut blocks);
        sb_debug!(
            CHANNEL,
            "AcpHalAllocateShapeContexts(src={}, eq={}, filt={}, dma={}, xma={}, pcm={}) -> S_OK (xma={:p})",
            ctx.num_src_contexts,
            ctx.num_eq_comp_contexts,
            ctx.num_filt_vol_contexts,
            ctx.num_dma_contexts,
            ctx.num_xma_contexts,
            ctx.num_pcm_contexts,
            ctx.xma_context_array
        );
        S_OK
    })
}

pub(crate) extern "win64" fn AcpHalReleaseShapeContexts() -> HResult {
    ffi_guard!(CHANNEL, "AcpHalReleaseShapeContexts", S_OK, {
        SHAPE_BLOCKS.lock().clear();
        S_OK
    })
}

const ACP_SLOTS: usize = 19;

/// Objet `IAcpHal` (non dérivé de `IUnknown` — vtable `acphal.h`) :
/// - slot 0 (`+0x00`) : `Connect(UINT32 cmdQueueLen, UINT32 msgQueueLen) -> HRESULT`
/// - slot 1 (`+0x08`) : `Disconnect() -> HRESULT`
/// - slot 2 (`+0x10`) : `SubmitCommand(type, id, flags, data, size) -> HRESULT`
/// - slot 3 (`+0x18`) : `GetNumMessages() -> UINT32`
/// - slot 4 (`+0x20`) : `PopMessage(ACP_MESSAGE*) -> bool`
/// - slot 5 (`+0x28`) : `Release() -> ULONG`
#[repr(C)]
struct AcpHalObject {
    vtbl: *const [usize; ACP_SLOTS],
    refs: AtomicU32,
    connected: std::sync::atomic::AtomicBool,
}

extern "win64" fn acp_connect(
    this: *mut AcpHalObject,
    cmd_queue_len: u32,
    msg_queue_len: u32,
) -> HResult {
    ffi_guard!(CHANNEL, "IAcpHal::Connect", E_INVALIDARG, {
        if this.is_null() {
            return E_POINTER;
        }
        // SAFETY: `this` vérifié non-nul, objet créé par `AcpHalCreate`.
        unsafe { (*this).connected.store(true, Ordering::Release) };
        sb_debug!(
            CHANNEL,
            "IAcpHal::Connect(cmd_q={cmd_queue_len:#x}, msg_q={msg_queue_len:#x}) -> S_OK"
        );
        S_OK
    })
}

extern "win64" fn acp_disconnect(this: *mut AcpHalObject) -> HResult {
    ffi_guard!(CHANNEL, "IAcpHal::Disconnect", E_INVALIDARG, {
        if this.is_null() {
            return E_POINTER;
        }
        // SAFETY: `this` vérifié non-nul, objet créé par `AcpHalCreate`.
        unsafe { (*this).connected.store(false, Ordering::Release) };
        sb_debug!(CHANNEL, "IAcpHal::Disconnect() -> S_OK");
        S_OK
    })
}

extern "win64" fn acp_submit_command(
    this: *mut AcpHalObject,
    cmd_type: u32,
    cmd_id: u32,
    flags: u32,
    _data: *const c_void,
    data_size: u32,
) -> HResult {
    ffi_guard!(CHANNEL, "IAcpHal::SubmitCommand", E_INVALIDARG, {
        if this.is_null() {
            return E_POINTER;
        }
        sb_debug!(
            CHANNEL,
            "IAcpHal::SubmitCommand(type={cmd_type}, id={cmd_id:#x}, flags={flags:#x}, size={data_size}) -> S_OK"
        );
        S_OK
    })
}

extern "win64" fn acp_get_num_messages(_this: *mut AcpHalObject) -> u32 {
    0
}

extern "win64" fn acp_pop_message(_this: *mut AcpHalObject, _out_msg: *mut c_void) -> u8 {
    0
}

extern "win64" fn acp_release(this: *mut AcpHalObject) -> u32 {
    if this.is_null() {
        return 0;
    }
    // SAFETY: `this` est notre objet, alloué par `Box` dans AcpHalCreate.
    unsafe {
        let left = (*this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            drop(Box::from_raw(this));
        }
        left
    }
}

extern "win64" fn acp_not_impl(_this: *mut AcpHalObject) -> HResult {
    sb_fixme!(CHANNEL, "méthode IAcpHal non documentée -> E_NOTIMPL");
    E_NOTIMPL
}

static ACP_VTBL: LazyLock<[usize; ACP_SLOTS]> = LazyLock::new(|| {
    let mut v = [acp_not_impl as *const () as usize; ACP_SLOTS];
    v[0] = acp_connect as *const () as usize;
    v[1] = acp_disconnect as *const () as usize;
    v[2] = acp_submit_command as *const () as usize;
    v[3] = acp_get_num_messages as *const () as usize;
    v[4] = acp_pop_message as *const () as usize;
    v[5] = acp_release as *const () as usize;
    v
});

pub(crate) extern "win64" fn AcpHalCreate(out: *mut *mut c_void, _reserved: u32) -> HResult {
    ffi_guard!(CHANNEL, "AcpHalCreate", E_OUTOFMEMORY, {
        if !plausible_ptr(out) {
            return E_POINTER;
        }
        let obj = Box::new(AcpHalObject {
            vtbl: &raw const *ACP_VTBL,
            refs: AtomicU32::new(1),
            connected: std::sync::atomic::AtomicBool::new(false),
        });
        // SAFETY: pointeur de sortie validé.
        unsafe { *out = Box::into_raw(obj).cast() };
        S_OK
    })
}

pub(crate) fn acphal_exports() -> HashMap<&'static str, usize> {
    let mut m: HashMap<&'static str, usize> = HashMap::new();
    m.insert("AcpHalCreate", AcpHalCreate as *const () as usize);
    m.insert(
        "AcpHalAllocateShapeContexts",
        AcpHalAllocateShapeContexts as *const () as usize,
    );
    m.insert(
        "AcpHalReleaseShapeContexts",
        AcpHalReleaseShapeContexts as *const () as usize,
    );
    m.insert("ApuCreateHeap", ApuCreateHeap as *const () as usize);
    m.insert("ApuAlloc", ApuAlloc as *const () as usize);
    m.insert("ApuFree", ApuFree as *const () as usize);
    m.insert(
        "ApuIsVirtualAddressValid",
        ApuIsVirtualAddressValid as *const () as usize,
    );
    m.insert("ApuMapApuAddress", ApuMapApuAddress as *const () as usize);
    m.insert(
        "ApuMapVirtualAddress",
        ApuMapVirtualAddress as *const () as usize,
    );
    m
}

// ==================== xapu (file de commandes + file de résultats) ====================

/// Résultat de commande `XApuDequeueResult` :
/// - `+0x00` : `command_type` (`1`, `2`, `3`, `5`...), recopié depuis `cmd+0x00` ;
/// - `+0x04` : `context_id` (index de contexte codec), recopié depuis `cmd+0x04` ;
/// - `+0x08` : `status` (`S_OK`) ;
/// - `+0x0C` : `reserved` (`0`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct XApuResult {
    pub command_type: u32,
    pub context_id: u32,
    pub status: i32,
    pub reserved: u32,
}

const _: () = {
    assert!(size_of::<XApuResult>() == 16);
    assert!(offset_of!(XApuResult, command_type) == 0);
    assert!(offset_of!(XApuResult, context_id) == 4);
};

#[derive(Default)]
struct XApuConn {
    results: VecDeque<XApuResult>,
}

static NEXT_HANDLE: AtomicUsize = AtomicUsize::new(0x5A90_0000);
static XAPU: LazyLock<Mutex<HashMap<usize, XApuConn>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn new_handle() -> usize {
    NEXT_HANDLE.fetch_add(4, Ordering::Relaxed)
}

/// `HRESULT XApuConnect(const void* cfg1, const void* cfg2, HANDLE* outHandle)`.
pub(crate) extern "win64" fn XApuConnect(
    _cfg1: *const c_void,
    _cfg2: *const c_void,
    out_handle: *mut usize,
) -> HResult {
    ffi_guard!(CHANNEL, "XApuConnect", E_OUTOFMEMORY, {
        if !plausible_ptr(out_handle) {
            return E_POINTER;
        }
        let h = new_handle();
        XAPU.lock().insert(h, XApuConn::default());
        // SAFETY: `out_handle` validé comme pointeur inscriptible.
        unsafe { *out_handle = h };
        sb_debug!(CHANNEL, "XApuConnect() -> S_OK (handle={h:#x})");
        S_OK
    })
}

/// `HRESULT XApuDisconnect(HANDLE)`.
pub(crate) extern "win64" fn XApuDisconnect(h: usize) -> HResult {
    ffi_guard!(CHANNEL, "XApuDisconnect", E_HANDLE, {
        if XAPU.lock().remove(&h).is_some() {
            S_OK
        } else {
            E_HANDLE
        }
    })
}

/// `HRESULT XApuEnqueueCommand(HANDLE, const void* command, UINT32 flags /*0 vu*/)`.
/// Complétée immédiatement (aucune APU matérielle) : recopie `command_type` (`+0x00`) et
/// `context_id` (`+0x04`) pour que `XApuDequeueResult` fasse avancer la machine à états codec.
pub(crate) extern "win64" fn XApuEnqueueCommand(
    h: usize,
    cmd: *const c_void,
    _flags: u32,
) -> HResult {
    ffi_guard!(CHANNEL, "XApuEnqueueCommand", E_OUTOFMEMORY, {
        if !plausible_ptr(cmd) {
            return E_INVALIDARG;
        }
        let mut map = XAPU.lock();
        let Some(conn) = map.get_mut(&h) else {
            return E_HANDLE;
        };
        // SAFETY: `cmd` validé ; toute commande XApu débute par `(command_type: u32, context_id: u32)`.
        let command_type = unsafe { cmd.cast::<u32>().read_unaligned() };
        // SAFETY: idem pour le champ `+0x04` (`context_id`).
        let context_id = unsafe { cmd.cast::<u32>().add(1).read_unaligned() };
        conn.results.push_back(XApuResult {
            command_type,
            context_id,
            status: S_OK,
            reserved: 0,
        });
        S_OK
    })
}

/// `HRESULT XApuDequeueResult(HANDLE, XAPU_RESULT* out)` — `E_PENDING` (négatif) si la file
/// est vide, sortie alors non modifiée.
pub(crate) extern "win64" fn XApuDequeueResult(h: usize, out: *mut XApuResult) -> HResult {
    ffi_guard!(CHANNEL, "XApuDequeueResult", E_INVALIDARG, {
        if !plausible_ptr(out) {
            return E_INVALIDARG;
        }
        let mut map = XAPU.lock();
        let Some(conn) = map.get_mut(&h) else {
            return E_HANDLE;
        };
        let Some(r) = conn.results.pop_front() else {
            return E_PENDING;
        };
        // SAFETY: pointeur de sortie validé.
        unsafe { out.write_unaligned(r) };
        S_OK
    })
}

/// `UINT32 XApuGetResultCount(HANDLE)` — 0 pour un handle inconnu.
pub(crate) extern "win64" fn XApuGetResultCount(h: usize) -> u32 {
    ffi_guard!(CHANNEL, "XApuGetResultCount", 0, {
        XAPU.lock().get(&h).map_or(0, |c| c.results.len() as u32)
    })
}

pub(crate) fn xapu_exports() -> HashMap<&'static str, usize> {
    let mut m: HashMap<&'static str, usize> = HashMap::new();
    m.insert("XApuConnect", XApuConnect as *const () as usize);
    m.insert("XApuDisconnect", XApuDisconnect as *const () as usize);
    m.insert(
        "XApuEnqueueCommand",
        XApuEnqueueCommand as *const () as usize,
    );
    m.insert("XApuDequeueResult", XApuDequeueResult as *const () as usize);
    m.insert(
        "XApuGetResultCount",
        XApuGetResultCount as *const () as usize,
    );
    m
}

// ==================== chad (XDsp*) ====================

static DSP_ACTIVE_STREAMS: AtomicU32 = AtomicU32::new(0);
static XDSP_HANDLES: LazyLock<Mutex<HashSet<usize>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// `HRESULT XDspActivate(...)` — active un flux DSP (émulé en logiciel).
pub(crate) extern "win64" fn XDspActivate() -> HResult {
    ffi_guard!(CHANNEL, "XDspActivate", E_OUTOFMEMORY, {
        DSP_ACTIVE_STREAMS.fetch_add(1, Ordering::AcqRel);
        S_OK
    })
}

/// `HRESULT XDspDeactivate(...)`.
pub(crate) extern "win64" fn XDspDeactivate() -> HResult {
    ffi_guard!(CHANNEL, "XDspDeactivate", E_OUTOFMEMORY, {
        let _ = DSP_ACTIVE_STREAMS
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
        S_OK
    })
}

/// `HRESULT XDspConnectWithMaximumStreamLimit(void* ringBuf, UINT32 ringSize, UINT32 streamLimit, UINT32 maxStreams, UINT32 flags, HANDLE* outHandle)`.
pub(crate) extern "win64" fn XDspConnectWithMaximumStreamLimit(
    ring_buf: *mut c_void,
    ring_size: u32,
    stream_limit: u32,
    max_streams: u32,
    flags: u32,
    out_handle: *mut usize,
) -> HResult {
    ffi_guard!(
        CHANNEL,
        "XDspConnectWithMaximumStreamLimit",
        E_OUTOFMEMORY,
        {
            if !plausible_ptr(out_handle) {
                return E_POINTER;
            }
            let h = new_handle();
            XDSP_HANDLES.lock().insert(h);
            // SAFETY: `out_handle` vérifié comme pointeur inscriptible.
            unsafe { *out_handle = h };
            sb_debug!(
                CHANNEL,
                "XDspConnectWithMaximumStreamLimit(buf={ring_buf:p}, sz={ring_size:#x}, limit={stream_limit}, max={max_streams}, flags={flags:#x}) -> S_OK (handle={h:#x})"
            );
            S_OK
        }
    )
}

/// `HRESULT XDspDisconnect(HANDLE)`.
pub(crate) extern "win64" fn XDspDisconnect(h: usize) -> HResult {
    ffi_guard!(CHANNEL, "XDspDisconnect", E_HANDLE, {
        if XDSP_HANDLES.lock().remove(&h) {
            S_OK
        } else {
            E_HANDLE
        }
    })
}

/// `HRESULT XDspSubmitCommand(HANDLE, const void* cmd)` — accepté sans effet (pas de DSP matériel).
pub(crate) extern "win64" fn XDspSubmitCommand(h: usize, cmd: *const c_void) -> HResult {
    ffi_guard!(CHANNEL, "XDspSubmitCommand", E_HANDLE, {
        if !plausible_ptr(cmd) {
            return E_INVALIDARG;
        }
        if XDSP_HANDLES.lock().contains(&h) {
            S_OK
        } else {
            E_HANDLE
        }
    })
}

pub(crate) fn chad_exports() -> HashMap<&'static str, usize> {
    let mut m: HashMap<&'static str, usize> = HashMap::new();
    m.insert("XDspActivate", XDspActivate as *const () as usize);
    m.insert("XDspDeactivate", XDspDeactivate as *const () as usize);
    m.insert(
        "XDspConnectWithMaximumStreamLimit",
        XDspConnectWithMaximumStreamLimit as *const () as usize,
    );
    m.insert("XDspDisconnect", XDspDisconnect as *const () as usize);
    m.insert("XDspSubmitCommand", XDspSubmitCommand as *const () as usize);
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apu_heap_alloc_map_free() {
        let mut va: *mut c_void = core::ptr::null_mut();
        let mut pa = 0u32;
        // Le tas est global au processus : on tolère qu'il existe déjà.
        let hr = ApuCreateHeap(0, 0x22_6E00);
        assert!(hr == S_OK || hr == E_ALREADY_INITIALIZED);
        assert_eq!(ApuCreateHeap(0, 16), E_ALREADY_INITIALIZED);
        assert_eq!(ApuAlloc(&mut va, &mut pa, 0, 0), E_INVALIDARG);
        assert_eq!(ApuAlloc(&mut va, &mut pa, 100, 3), E_INVALIDARG);
        assert_eq!(ApuAlloc(&mut va, &mut pa, 4096, 0x800), S_OK);
        assert!(!va.is_null());
        assert_eq!(pa % 0x800, 0);
        assert_eq!(ApuMapApuAddress(pa), va);
        assert_eq!(ApuMapVirtualAddress(va, 0x800), pa);
        assert_eq!(ApuIsVirtualAddressValid(va, 0x800), WIN_TRUE);
        assert_eq!(ApuIsVirtualAddressValid(va, 0x2000), WIN_FALSE);
        // SAFETY: bloc de 4096 octets alloué ci-dessus, zéro-initialisé.
        unsafe {
            assert_eq!(*va.cast::<u8>().add(4095), 0);
            *va.cast::<u8>() = 0x5A;
        }
        let mut va2: *mut c_void = core::ptr::null_mut();
        assert_eq!(ApuAlloc(&mut va2, core::ptr::null_mut(), 64, 0), S_OK);
        assert_ne!(va, va2);
        assert_eq!(ApuFree(va), S_OK);
        assert_eq!(ApuFree(va), E_INVALIDARG);
        assert_eq!(ApuIsVirtualAddressValid(va, 0x40), WIN_FALSE);
        assert_eq!(ApuFree(va2), S_OK);
        let mut huge: *mut c_void = core::ptr::null_mut();
        assert_eq!(ApuAlloc(&mut huge, &mut pa, u32::MAX, 0), E_OUTOFMEMORY);
    }

    #[test]
    fn apu_translation_for_host_buffers() {
        let buf = vec![0u8; 0x3000];
        let p = buf.as_ptr().cast::<c_void>();
        assert_eq!(ApuIsVirtualAddressValid(p, 0x800), WIN_TRUE);
        let apu = ApuMapVirtualAddress(p, 0x800);
        assert!(apu >= XLATE_APU_BASE);
        assert_eq!(ApuMapApuAddress(apu), p.cast_mut());
        // Même buffer : même traduction ; décalage interne préservé.
        assert_eq!(ApuMapVirtualAddress(p, 0x800), apu);
        // SAFETY: décalage dans `buf`.
        let p2 = unsafe { p.byte_add(0x100) };
        assert_eq!(ApuMapVirtualAddress(p2, 0x40), apu + 0x100);
        assert_eq!(ApuIsVirtualAddressValid(core::ptr::null(), 0x40), WIN_FALSE);
        assert_eq!(ApuMapVirtualAddress(core::ptr::null(), 0x40), 0);
        assert!(ApuMapApuAddress(0xFFFF_FFF0).is_null());
    }

    #[test]
    fn acphal_shape_contexts_and_interface() {
        let mut obj: *mut c_void = core::ptr::null_mut();
        assert_eq!(AcpHalCreate(core::ptr::null_mut(), 0), E_POINTER);
        assert_eq!(AcpHalCreate(&mut obj, 0), S_OK);
        // SAFETY: `IAcpHal` retourné ci-dessus (0=Connect, 1=Disconnect, 2=SubmitCommand,
        // 3=GetNumMessages, 4=PopMessage, 5=Release, 6+=E_NOTIMPL).
        unsafe {
            let vt = *obj.cast::<*const usize>();
            let connect: extern "win64" fn(*mut c_void, u32, u32) -> HResult =
                core::mem::transmute(*vt);
            let disconnect: extern "win64" fn(*mut c_void) -> HResult =
                core::mem::transmute(*vt.add(1));
            let submit: extern "win64" fn(
                *mut c_void,
                u32,
                u32,
                u32,
                *const c_void,
                u32,
            ) -> HResult = core::mem::transmute(*vt.add(2));
            let num_msgs: extern "win64" fn(*mut c_void) -> u32 = core::mem::transmute(*vt.add(3));
            let pop_msg: extern "win64" fn(*mut c_void, *mut c_void) -> u8 =
                core::mem::transmute(*vt.add(4));
            let release: extern "win64" fn(*mut c_void) -> u32 = core::mem::transmute(*vt.add(5));
            let other: extern "win64" fn(*mut c_void) -> HResult = core::mem::transmute(*vt.add(6));
            let payload = 0xC0u32;
            assert_eq!(connect(obj, 0x1000, 0x1000), S_OK);
            assert_eq!(
                submit(
                    obj,
                    2,
                    0xF0F0_F0F0,
                    u32::MAX,
                    (&raw const payload).cast(),
                    0
                ),
                S_OK
            );
            assert_eq!(num_msgs(obj), 0);
            assert_eq!(pop_msg(obj, core::ptr::null_mut()), 0);
            assert_eq!(other(obj), E_NOTIMPL);
            assert_eq!(disconnect(obj), S_OK);
            assert_eq!(release(obj), 0);
        }
        let mut ctx = AcpShapeContexts {
            num_xma_contexts: 0x15E,
            ..AcpShapeContexts::default()
        };
        assert_eq!(AcpHalAllocateShapeContexts(&mut ctx), S_OK);
        assert_eq!(ctx.num_xma_contexts, 0x15E);
        assert!(ctx.src_context_array.is_null());
        assert!(!ctx.xma_context_array.is_null());
        assert_eq!(ctx.xma_context_array as usize % 128, 0);
        // SAFETY: 0x15E contextes de 128 octets alloués ci-dessus (couvre largement 64 o/contexte).
        assert!(
            unsafe { core::slice::from_raw_parts(ctx.xma_context_array.cast::<u8>(), 0x15E * 64) }
                .iter()
                .all(|&b| b == 0)
        );
        assert_eq!(AcpHalReleaseShapeContexts(), S_OK);
    }

    #[test]
    fn xapu_enqueue_dequeue_counts() {
        let mut h = 0usize;
        assert_eq!(
            XApuConnect(core::ptr::null(), core::ptr::null(), core::ptr::null_mut()),
            E_POINTER
        );
        assert_eq!(
            XApuConnect(core::ptr::null(), core::ptr::null(), &mut h),
            S_OK
        );
        assert_ne!(h, 0);
        let cmd = [1u32, 42, 0, 0];
        for _ in 0..3 {
            assert_eq!(XApuEnqueueCommand(h, cmd.as_ptr().cast(), 0), S_OK);
        }
        assert_eq!(XApuGetResultCount(h), 3);
        let mut r = XApuResult::default();
        assert_eq!(XApuDequeueResult(h, &mut r), S_OK);
        assert_eq!(
            r,
            XApuResult {
                command_type: 1,
                context_id: 42,
                status: S_OK,
                reserved: 0,
            }
        );
        assert_eq!(XApuDequeueResult(h, &mut r), S_OK);
        assert_eq!(XApuDequeueResult(h, &mut r), S_OK);
        assert_eq!(XApuDequeueResult(h, &mut r), E_PENDING);
        assert_eq!(XApuGetResultCount(h), 0);
        assert_eq!(XApuDisconnect(h), S_OK);
        assert_eq!(XApuEnqueueCommand(h, cmd.as_ptr().cast(), 0), E_HANDLE);
        assert_eq!(XApuDisconnect(h), E_HANDLE);
    }

    #[test]
    fn chad_dsp_connect_submit_disconnect() {
        let mut ring = [0u8; 64];
        let cmd = [1u8; 8];
        let mut h = 0usize;
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                ring.as_mut_ptr().cast(),
                ring.len() as u32,
                0x1E,
                0x80,
                1,
                core::ptr::null_mut(),
            ),
            E_POINTER
        );
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                ring.as_mut_ptr().cast(),
                ring.len() as u32,
                0x1E,
                0x80,
                1,
                &mut h,
            ),
            S_OK
        );
        assert_ne!(h, 0);
        assert_eq!(XDspActivate(), S_OK);
        assert_eq!(XDspSubmitCommand(h, cmd.as_ptr().cast()), S_OK);
        assert_eq!(
            XDspSubmitCommand(0x1234_5678, cmd.as_ptr().cast()),
            E_HANDLE
        );
        assert_eq!(XDspDisconnect(h), S_OK);
        assert_eq!(XDspDisconnect(h), E_HANDLE);
        assert_eq!(XDspDeactivate(), S_OK);
    }
}
