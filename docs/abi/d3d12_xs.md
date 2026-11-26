# d3d12_xs / Xbox Series D3D12 — Référence ABI (GTA6 1.0.2.1)

État : synthèse croisée de la **doc publique GDK** (Microsoft Learn / devdocs.xbox.com),
des mesures publiques sur le **même package 1.0.2.1** (Leonida / LONDBackup / xcl /
americas-recomp / TuxBox / SCARAB), du binaire `game_scarlett_master.exe`
(scan `.text` des appels vtable + `llvm-objdump`), et du code ScarletBridge
(`crates/sb-hle/src/d3d12_xs.rs`, `gfx10_descriptors.rs`, `gfx10_tiling.rs`,
`crates/sb-hle/src/root_signature.rs`).

Légende de confiance (reprise de Leonida) :
- **Vérifié** — mesuré sur le binaire / la doc publique, ou déjà présent dans le repo.
- **Rapporté** — mesuré par un tiers sur le même package, non reproduit ici.
- **Déduit** — suit d'une règle documentée + ancres.
- **Ouvert** — aucune preuve ; à mesurer (Ghidra / shader).

---

## 1. Vtable `ID3D12Device` console (slots)

La console expose les méthodes PC aux slots **0–43**, puis des extensions console à partir
de **44**. L'ordre des extensions ne suit **pas** la vtable PC — c'est un bloc appendu
mesuré par appel, pas une chaîne d'interfaces PC.

| Slot | Nom | Signature (RCX=this) | Confiance |
|---|---|---|---|
| 44 | `CreatePlacedResourceX` | `(u64 va, const D3D12_RESOURCE_DESC*, UINT state, const void* clearValue, REFIID, void** out)` | Vérifié |
| 48 | `CreateCommandQueueX` | `(const D3D12_COMMAND_QUEUE_DESC*, REFIID, void** out)` | Rapporté |
| 52 | `SetDebugFlagsX` | `(UINT flags)` | Rapporté |
| 55 | `CreateDerivedPipelineStateX` | tags 0–3 (PSO dérivé), tag 5 = stencil masks | Déduit |
| 56 | `DeserializeGraphicsPipelineStateX` | — | Rapporté |
| 57 | `DeserializeGraphicsPipelineState` | `(rootSignature, 7 blocs {ptr,size}, …)` — sans `0xFFFFFFFF` | Déduit |
| 60 | `CreateGraphicsPipelineStateX` | `(const D3D12_GRAPHICS_PIPELINE_STATE_DESC*, REFIID, void**)` | Rapporté |
| 61 | `CreateSamplerX` | `(const D3D12_SAMPLER_DESC*, REFIID, void**)` | Rapporté |
| 62 | `CreateComputePipelineStateX` | `(const D3D12_COMPUTE_PIPELINE_STATE_DESC*, REFIID, void**)` | Vérifié |
| 66 | `DeserializeGraphicsPipelineStateX` | — | Déduit |
| 67 | `DeserializeComputePipelineStateX` | `(ID3D12RootSignature*, puis 4 paires {ptr,size}: kind0, kind1, kind6, kind7)` — struct 0x48 | Vérifié (FSPX) |
| 73 | `CreateCommandListX` | `(const void* desc[16B], ID3D12CommandAllocator*, ID3D12PipelineState*, REFIID, void** out)` — `desc[0]` = type | Vérifié |
| 74 | `RegisterPagePoolX` | — | Rapporté |
| 75 | `UnregisterPagePoolX` | — | Rapporté |
| 76 | `CreateCommittedResource` (console) | `(heapProps, flags, desc, state, clearValue, REFIID, out)` | Vérifié |
| 78 | `SetFrameIntervalX` | `(IDXGIOutput* output, UINT interval, UINT latency, UINT flags)` | Vérifié |
| 79 | `ScheduleFrameEventX` | `(UINT event, UINT offset, void* ancillary, UINT flags)` | Vérifié |
| 80 | `WaitFrameEventX` | `(UINT event, UINT timeout, void* ancillary, UINT flags, UINT64* token)` | Vérifié |
| 81 | `GetFrameStatisticsX` | `(UINT64 token, UINT typeMask, UINT* count, void* stats)` | Vérifié |
| 86 | `CreatePipelineState` (streams) | `(const void* streamDesc, …)` — flux 0x2B0 octets, sous-objets console (type 24 = mesh, 23 inconnu) | Déduit |
| 108 | `GetResourceAllocationInfo1` (console) | `(UINT visibleMask, UINT n, const D3D12_RESOURCE_DESC*, D3D12_RESOURCE_ALLOCATION_INFO1*)` → `{Size,Alignment}` (16o) dans RCX+RAX | Vérifié |
| 127 | `CreateCommittedResource3`-shape | `(reservation*, UINT flags, const D3D12_RESOURCE_DESC*, UINT state, void* clear, …, REFIID, void**)` | Déduit |
| 133 | `CreatePlacedResourceX` | `(u64 va, const D3D12_RESOURCE_DESC*, UINT state, const void* clearValue, REFIID, void** out)` | Vérifié |

**Slots encore ouverts** (à mesurer au premier appel réel) :
- **Device slot 70** (`0x230`). 153 appels dans le binaire. Les appels observés ont la forme
  `mov rcx,obj ; lea rdx,[rsp+0x60] ; call [vt+0x230]` — `(this, void* out)` avec un tampon de
  96 octets, dans le **compilateur de shaders** du titre (fonctions de math matrices/vecteurs),
  pas forcément sur l'`ID3D12Device`. Deux hypothèses concurrentes dans le repo :
  * « SRV mémoire placée » (descripteur SRV écrit via `write_descriptor_slot_compact`, `d3d12_views`),
  * « commit/upload + flush cache » (4ᵉ argument = base d'une boucle `clwb`).
  → À trancher en traçant `rcx` (est-ce bien le device ?) au premier appel avec `SB_TRACE_API=1`.
- **List slots 131 / 132** (`0x418` / `0x420`) : la vtable console de la **liste de commandes**
  est plus courte que ça chez certains harnais (128 slots max) ; le titre les appelle quand même.
  Dans le binaire, 131 est appelé `(this)` sans autre argument visible (retourne un pointeur),
  132 `(this, …)`. Rôle inconnu ; ne jamais répondre `S_OK` en silence (le titre ignore les
  échecs, mais un mauvais layout corrompt). → `E_NOTIMPL` + log des arguments.
- **Queue slots SuspendX/ResumeX/PresentX** : PresentX est **30** (ancien layout) ou **32**
  (récent) ; SuspendX/ResumeX n'ont **pas** de slot public mesuré.

---

## 2. Cadence de trame (frame pacing)

Les 4 méthodes device (slots 78–81) + 3 méthodes queue sont le **seul** chemin de présentation
d'un titre GDKX : pas d'`IDXGISwapChain`. DXGI ne sert qu'à trouver la sortie
(`IDXGIDevice1 → GetAdapter → EnumOutputs`).

```
HRESULT SetFrameIntervalX(IDXGIOutput* output,
                          UINT interval,          // période en µs (ex. 16667 = 60 Hz)
                          UINT allowedFrameLatency, // frames in flight - 1
                          UINT flags);            // D3D12XBOX_FRAME_INTERVAL_FLAG_NONE

HRESULT ScheduleFrameEventX(UINT event,           // D3D12XBOX_FRAME_EVENT_ORIGIN
                            UINT offset,          // décalage intra-frame (0 dans les samples)
                            void* ancillary,      // NULL dans les samples
                            UINT flags);          // D3D12XBOX_SCHEDULE_FRAME_EVENT_FLAG_*

HRESULT WaitFrameEventX(UINT event,
                        UINT timeout,             // INFINITE
                        void* ancillary,          // NULL
                        UINT flags,
                        UINT64* token);           // out : D3D12XBOX_FRAME_PIPELINE_TOKEN

HRESULT GetFrameStatisticsX(UINT64 token,
                            UINT typeMask,        // bits FRAME_INTERVAL|FRAME_EVENT|RENDER|PRESENT|DISPLAY
                            UINT* count,          // in/out
                            D3D12XBOX_FRAME_STATISTICS* stats); // S_FALSE ou count court = "pas dispo"

HRESULT PresentX(UINT planeCount,
                 const D3D12XBOX_PRESENT_PLANE_PARAMETERS* planes,
                 const D3D12XBOX_PRESENT_PARAMETERS* params); // NULL dans les samples simples

HRESULT SuspendX(UINT flags);   // 1 arg (0) ; aucun autre thread ne doit render
HRESULT ResumeX(void);          // puis re-SetFrameIntervalX + ScheduleFrameEventX
```

Sémantique mesurée (Leonida) :
- `SetFrameIntervalX` arme la grille vblank ; `ScheduleFrameEventX` arme l'événement *origin*.
- `WaitFrameEventX` retourne au prochain origin avec un token croissant (1, 2, 3… ; `0` = token nul),
  et bloque tant que des frames présentées attendent leur vblank.
- Un `PresentX` avant l'armement de l'event n'est pas pacé (affiché immédiatement).
- `SuspendX` abandonne interval/event/frames en vol et refuse les presents ; `ResumeX` réautorise
  mais les waits échouent jusqu'à un nouveau `SetFrameIntervalX`+`ScheduleFrameEventX`.
- `PresentX(0, NULL, NULL)` présente un écran noir avant la libération des ressources.
- `D3D12XBOX_FRAME_STATISTICS` : `Type` à +0, `origin` à +0x10, `flip` à +0x18 (≥ 0x20 octets) ;
  le layout complet (union + PlaneIndex/PercentScanned) reste **ouvert**.

---

## 3. Format des programmes natifs (`CreatePipelineStateX` / `CreateComputePipelineState`)

Le « chunk DXIL de 484 octets presque sans bitcode » est la clé :

1. **Conteneur DXBC** standard (`DXBC` magic, parties `SFI0 ISG1 OSG1 PSV0 RTS0 HASH DXIL PRIV`).
2. Le chunk **`DXIL` est un stub** : son `DxilProgramHeader` a pour payload le marqueur 4 octets
   **`NOBC`** (pas de vrai bitcode). Le **stage** = 16 bits hauts du premier `u32` du payload DXIL.
3. Immédiatement après le header DXIL, une table **`XDAT`** référence des sous-blocs :
   - `XDAT_HASH` (0x12) : hash shader 16 octets ;
   - `XDAT_XBCH` (0x0D) : conteneur compressé **`XBCH`** (en-tête 24 octets + flux zlib) → blob **`FSSM`**.
4. Dans le blob FSSM décompressé : **code RDNA2 (gfx10.3)** à **offset `+0xC0`**, taille `+0xC8`.
5. **Prologue 10 dwords** avant le code (dans 15 522 / 24 804 shaders) : 4 dwords d'en-tête puis
   deux mots VOP3 **opcode 0x180** — à **retirer** avant décodage (no-ops matériels porteurs du
   hash, `llvm-mc` les refuse). Couper au dernier `s_endpgm` (le padding `s_nop`/`s_code_end` après
   n'est pas du code).

### FSPX (payload `ACCC` du FSR4 FidelityFX — même programme, autre enveloppe)

```
u32 'FSPX' ; u32 version ; u32 count ; u32 total_size ;
count × { u32 kind, u32 offset, u32 size, u32 0 }
```
| Kind | Taille | Rôle |
|---|---|---|
| 0 | 28 o | état dispatch : 7×u32. w3=NumThreadsX/Y, w4=NumThreadsZ + **bit20=wave32**, w5=COMPUTE_PGM_RSRC1, w6=COMPUTE_PGM_RSRC2 (champ **USER_SGPR**) |
| 1 | 20 o | inconnu (optionnel) |
| 6 | 768…41 536 o | **le programme RDNA2** (prologue 36 octets + code), à offset 0x100 |
| 7 | 152…696 o | records ressources/hash : `0x403` début, `0x41`/`0x42` = registres (SRV 0x300 / CBV 0x302 / UAV 0x303 / Sampler 0x002), `0x43` = hash 16 o |

La description passée à `DeserializeComputePipelineStateX` (slot 67) est la struct **0x48** :
```
+0x00 root signature
+0x08,+0x10 kind0 ptr,size ; +0x18,+0x20 kind1 ptr,size
+0x28,+0x30 kind6 ptr,size ; +0x38,+0x40 kind7 ptr,size
```

### Bibliothèque de pipelines (`shaders.rpf`, zone `PS 00 09`)

Header 0x80 ; puis 25 471 × **0x70** records PSO graphics, 2 693 × **0x18** records PSO compute,
**8 octets** × (meta blob count, program count), puis sections blob et code (offsets alignés 256).
Programs = 21 522 blobs RDNA2 natifs. Le programme n'est pas du DXIL : c'est du **code machine
gfx10.3** (opérandes `v_dot4_i32_i8`, `image_bvh64_intersect_ray`, NGG/meshlet `exp prim`).

---

## 4. Plan des registres RDNA2 (user SGPR)

Règle matérielle (AMD RDNA2 ISA §3.12.2 « SGPR Initialization ») : **seuls les champs activés sont
chargés, et ils sont compactés dans des SGPR consécutifs** — l'ordre est fixé par le registre de
config `SPI_SHADER_PGM_RSRC2_*` de chaque stage.

Ordre mesuré/documenté :
- **PS** : d'abord `0..32` dwords de **user data** (`RSRC2_PS.user_sgpr`), puis
  `{bc_optimize, prim_mask, lds_offset}`, puis `{ps_wave_id, ps_wave_index}` (si `wave_cnt_en`),
  puis collision wave ID, etc.
- **VS** : user data d'abord, puis valeurs système (vertex ID, instance ID, primitive ID, …).
- **CS** : user data d'abord (8 ou 14 user SGPR dans les 29 shaders FSR4), puis TGID_X/Y/Z si activés.

Donc sur RDNA2 **desktop**, les user data commencent à **s0**. Le décalage « s4 au lieu de s0 » que
tu observes vient du prologue **Xbox** : les shaders NGG du titre réservent `s0–s3` avant les user
data (pointeur de *fetch shader* / vertex buffer table / pointeur de fonction `s_swappc_b64 s[4:5]`),
donc le **premier user SGPR est s4**. C'est cohérent avec :
- le prologue 10-dwords (4 dwords d'en-tête = ces 4 SGPR réservés),
- `s_swappc_b64 s[4:5], s[4:5]` (TuxBox) — appel indirect via s4,
- le chargement bindless `s_load_dwordx8 s[16:23], s[10:11], s16` (heap pointer dans un user SGPR
  `s[10:11]`, offset dans un SGPR).

**À valider par shader** (les 34/42 échecs) : le nombre exact de SGPR réservés (4 ?) dépend du
prologue réel de chaque shader et du flag RSRC2. Règle opératoire : lire le prologue (4 dwords
d'en-tête) avant de fixer la base des user SGPR. Le champ `USER_SGPR` de `COMPUTE_PGM_RSRC2` donne
le *nombre* de user SGPR, pas leur base.

---

## 5. Structures matérielles & layout mémoire

### Descripteurs (déjà encodés dans `gfx10_descriptors.rs`)
| Descripteur | Registres | Taille | Usage |
|---|---|---|---|
| `V#` | `SQ_BUF_RSRC_WORD0..3` | **16 o** | CBV, SRV/UAV buffer (raw/structured) |
| `T#` | `SQ_IMG_RSRC_WORD0..7` | **32 o** | SRV/UAV texture (1D/2D/3D/Cube/Array/MSAA) |
| `S#` | `SQ_IMG_SAMP_WORD0..3` | **16 o** | Samplers |

### Tuilage (swizzle) & règles de sélection
- **PipeConfig** : Series X = 32 pipes / 8 packers ; Series S = 8 pipes / 4 packers
  (tables `gfx10SwizzlePattern.h` de Mesa, `crates/sb-gpu/src/gfx10_tiling.rs`).
- **Modes** (`DSTORAGE_SWIZZLE_MODE`, `dstorage_xs.h`) :
  `NONE=0`, `4K_4K_8K=1`, `4K_4K_24K=2`, `4K_12K_4K_4K_8K=3`, `4K_12K_4K_12K=4`.
- **Sélection** (`XGSuggestSwizzleMode(desc, u32, D3D12_TEXTURE_LAYOUT* out)`) : pour un layout
  explicite `0x100..0x11F`, mode = `layout & 0x1F`. Pour layout 0/2 : choix par taille de format
  (D32_S8X24 = 64 bits/px) et dimensions ; 1D → linéaire (mode 0). → Implémenté partiellement
  dans `xg_tiling.rs`/`gfx10_tiling.rs`.
- **Format explicite** : layout champ `0x100 | mode` (bit 8 = swizzle explicite).

### Alignement des allocations placées & tailles de descripteurs
- `CreatePlacedResourceX` (slot 44/133) : buffer à adresse **64 KiB**-alignée en mémoire unifiée
  (place dans son tas UMA) ; texture → détile puis ré-upload après écritures CPU.
- `GetResourceAllocationInfo` console (slot 25/108) répond les **tailles tuilées** : un RT
  1920×1080 RGBA8 = **8 847 360 o** (pas 8 323 072 PC) ; alignement **64 KiB** (buffers) /
  **0x10000** (textures).
- Incrément de descripteur : layer-chosen 32/32 (CBV·SRV·UAV / sampler) tant que la valeur console
  n'est pas mesurée ; RTV/DSV host-only (pas shader-visible).

---

## 6. Exports `d3d12_xs.dll` (surface mesurée)

23 exports (SCARAB) — ordre d'ordinal :
`D3D12ZeroMemoryX` (console fast-zero = memset), `PixGetPixieEntryPoints` (PIX),
`D3D10CreateBlob`, `D3D12ConfigureVirtualMemoryX` (1 ptr → bloc 32 o, dword+4 = count),
`D3D12CreateDevice`, `D3D12CreateRootSignatureDeserializer`,
`D3D12CreateVersionedRootSignatureDeserializer`, `D3D12EnableExperimentalFeatures`,
`D3D12GetDebugInterface`, `D3D12SerializeRootSignature`, `D3D12SerializeVersionedRootSignature`,
`D3D12UploadCustomMicrocodeX` (console — le « shader seam » : injecte du microcode pré-compilé),
`D3D12ConsCreateDevice` (ordinal 13, alias public `D3D12XboxCreateDevice`),
`D3D12ConsEnableMemoryProfiling`, puis les 4 `DXGIX*` libres aux ordinals **19–22**
(`DXGIXGetFrameStatistics`=19, `DXGIXPresentArray`=20, `DXGIXSetFrameNotification`=21,
`DXGIXSetVLineNotification`=22). `XGCreateTextureComputer(desc, XGTextureAddressComputer**)` et
`XGSuggestSwizzleMode(desc, u32, D3D12_TEXTURE_LAYOUT*)` viennent de `xg.dll`.

Note racine (Leonida, shim d3d12_xs.cpp) : le flag word racine Xbox met des bits dans l'octet
haut (observé `0x03000000`) que le sérialiseur PC rejette → **copier la description en vidant cet
octet** avant `D3D12SerializeVersionedRootSignature`.

---

## 7. Interfaces GDK restantes (`XPackage`)

`XPackage.h` / `xgameruntime.lib` (fonctions au C ABI, pas COM) :
`XPackageEnumeratePackages(kind, scope, context, callback)` → callback
`bool(void* ctx, const XPackageDetails*)` ;
`XPackageGetCurrentProcessPackageIdentifier`, `XPackageIsPackagedProcess`,
`XPackageMount` (déprécié) / `XPackageMountWithUiAsync` / `XPackageGetMountPath(handle,size,path)` /
`XPackageGetMountPathSize` / `XPackageCloseMountHandle`, `XPackageRegisterPackageInstalled`,
`XPackageRegisterInstallationProgressChanged`, `XPackageEstimateDownloadSize`,
`XPackageFindChunkAvailability`, `XPackageUninstallPackage`, `XPackageCreateInstallationMonitor`, …

`XPackageDetails` (C struct) : `packageIdentifier`, `XVersion version`, `XPackageKind kind`,
`displayName`, `description`, `publisher`, `storeId`, `bool installing`, `uint32 index`,
`uint32 count`, `bool ageRestricted`, `titleID`.

Pour un lancement hors-packaging, le minimum viable est `XPackageIsPackagedProcess` → `false`
et `XPackageGetCurrentProcessPackageIdentifier` → échec propre (`E_…`), sans monter de DLC.
