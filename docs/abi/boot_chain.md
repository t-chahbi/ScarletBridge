# Chaîne de boot GTA6 (1.0.2.1) — état et bloqueur courant

Suivi du `./target/release/scarletbridge run game_scarlett_master.exe`. Objectif : lancer le titre.

## Progression atteinte

Le titre passe proprement :
1. Chargement PE32+ + TEB/PEB + TLS + IAT.
2. `D3D12CreateDevice` → device console (vtable 0..43 PC + extensions 44+).
3. Ouverture de **tous les `.rpf`** via DirectStorage (`appdata0`, `common`, `data`, `shaders`,
   `anim`, `levels`, `navmeshes`, `packs`, `textures`, `audio`, `script`) — aucune erreur.
4. Création de command queues (slot 48), command lists (slot 73), PSO (slots 62/67/86),
   root signatures, ressources placées (slot 133), CV/SRV (slot 70), heaps.
5. **Compilation des 29 compute FSPX** de `amd_fidelityfx_upscaler_xbox.dll`
   (slot 67 `DeserializeComputePipelineStateX`) — repli « non natif » quand la traduction
   RDNA2→SPIR-V échoue (ressources non résolues, `image_sample_l`/`image_gather4_lz`).
6. ~28 threads workers créés `CREATE_SUSPENDED` (entrée `0x142215ea0`).

## Bloqueur : SIGSEGV à `0x140b5a5f8` (t≈2.28 s)

`0x140b5a5d0` est un **hash + lookup `std::unordered_map`** (constante cityhash libc++
`0x9DDFEA08EB382D69`). Première instruction :

```c
lVar16 = *(longlong *)(*param_1 + 0x68);   // param_1[0] == NULL → lecture 0x68 → faute
```

La clé `param_1` = `{object*, object2*, u16, u16, u8, u8, u8, 0x1c04, 0}`. Le champ `[0]`
(l'objet) est **NULL** parce que le lookup dans le **registre de types global `0x149dd6ef0`**
renvoie NULL :

```c
object = registry[0xc78][ (u32_registry[0xc68][name_index] >> 0xf) & 0x1ff ];
```

- Tableau de **noms** `[0xc68]` : **rempli** (connu à la compilation).
- Tableau d'**objets** `[0xc78]` : **vide** (objets non chargés au runtime).

Deux déclencheurs :

| Chemin | Garde | Conséquence |
|---|---|---|
| Init statique `0x145e50f40` (4 types → globals `0x149dd6f00..f18`), thread principal | `__try/__except` `0x1456a1e5a` → `EXCEPTION_EXECUTE_HANDLER` | toléré (fautes 2×) |
| Tâche du pool workers (`0x142215ea0` → `0x140032764` → hash) | **aucune** | crash |

### Diagnostic

Le registre de types est vide car les **types/effets ne sont pas chargés** au moment où le
système d'effets les consulte. Les lectures DirectStorage **réussissent** (aucune erreur zlib/
handle/BCPack dans le log), donc ce n'est pas un échec de lecture d'archive visible. Le thread
principal tolère le NULL (par design, `__try`), le worker non — un chemin du jeu normalement
masqué par le timing.

### Pistes restantes (par ordre de probabilité)

1. **Vérifier l'exactitude des données DirectStorage** (pas seulement l'absence d'erreur) :
   dumper une lecture (`file.read_exact_at(offset, size)`) et la comparer au `.rpf` brut.
   Un offset/une décompression console faux ferait échouer le parse RPF → types non chargés.
2. **Tracer la fonction d'enregistrement des types** (écriture `registry[0xc78][idx]`) pour
   voir si elle est atteinte et pourquoi elle ne peuple pas.
3. **Complétion async DirectStorage** (status array `cd66d752-…`) : si la notification de
   fin de lecture est en avance, le jeu poursuit l'init avant le chargement du contenu.

## Vérifications faites depuis

- **Lectures DirectStorage correctes** : trace `readX` → les ~4 000 requêtes viennent **toutes
  de `G:\shaders.rpf`**, sont du **zlib valide** (`78 da`) et se décompressent exactement en
  **65 536 octets** (vérifié sur `shaders.rpf` à l'offset tracé). Le chargement de shaders
  fonctionne.
- **Le jeu ne lit jamais `data.rpf`/`common.rpf`** (types) avant le crash : la trace ne montre
  que `shaders.rpf`. Le chargement des types est une **phase de boot ultérieure**.
- **Le worker fautif fait le « commit » de la session de cache de shaders**
  (`0x1423cf0d0` : flush/teardown, appels `0x142483f40`/`0x140c9e5e0`/`0x145eb2a00`) et
  hashe une ressource dont le **type est NULL** (registre vide).

**Conclusion affinée** : l'ordre de boot du jeu est `shaders → commit du cache de shaders →
chargement des types (data.rpf) → init des effets`. Le **commit du cache référence des types
avant leur chargement** — un ordre normalement masqué par le timing (le chargement des types
précède le commit sur vraie console). Piste restante : trouver ce qui déclenche/retarde le
chargement des types (`data.rpf`) — probablement une tâche async du job system ou un signal de
complétion DirectStorage.

## Confirmation finale (trace des soumissions + tolérance NULL)

- **Trace `enqueueX`** (soumissions DirectStorage) : les 60 lignes échantillonnées sont **toutes
  `G:\shaders.rpf`** — le jeu **n'enfile jamais** `data.rpf`. Le chargement des types n'est pas
  seulement retardé, il **n'est jamais amorcé** avant le crash.
- **`SB_TOLERATE_NULL=1`** (saut des accès NULL non gérés) : le boot avance (14 accès sautés,
  puis 22 dans un autre run) mais **re-plante sur un pointeur NULL dérivé** (`0x1100`, `mov
  rcx,[rcx]`) : sauter les accès NULL ne suffit pas, le jeu **utilise** le type comme pointeur.
  → **Le registre de types doit réellement être peuplé** ; aucune tolérance de faute ne remplace
  le chargement.

## Outils mis en place

- Projet Ghidra headless : `/tmp/opencode/ghidra_proj/SB` (binaire importé, `-noanalysis`).
- Script `DecompileAt.java` (décompilation ciblée), `scan_vtable.py` (disp8+disp32), `scan_xref.py`,
  `pe_pdata.py` (`.pdata`/UNWIND), `scan_disp.py`.
- Traceur de points d'arrêt invités : `SB_BREAKPOINTS=0xADDR,...` (one-shot `int3` + backtrace).
- Traces HLE : `readX`/`enqueueX` (DirectStorage), `SB_TRACE_SEH`, `SB_TOLERATE_NULL`.
- Dépôts de référence clonés : `xcl` (ivall/xcl), `LONDBackup` (données/analyse Leonida).

## Références externes (même package 1.0.2.1)

- `LONDBackup/docs/*` : formats RPF9/FSSM/FSPX, shaders, PSO, boot (non exécuté côté Leonida).
- `xcl` : compatibilité Windows (titres retail jouables) ; formats console mesurés.
