//! Tests de traduction RDNA 2 → SPIR-V : programmes écrits à la main (assemblés par llvm-mc),
//! module validé par `spirv-val` (ignoré avec un message si l'outil est absent).

use std::collections::BTreeSet;
use std::io::Write;
use std::process::Command;

use super::test_programs::PROGRAMS;
use super::*;

fn program(name: &str) -> &'static super::test_programs::Program {
    PROGRAMS
        .iter()
        .find(|p| p.name == name)
        .unwrap_or_else(|| panic!("programme {name}"))
}

fn wave_of(p: &super::test_programs::Program) -> WaveSize {
    if p.wave == 64 {
        WaveSize::W64
    } else {
        WaveSize::W32
    }
}

fn buffer_table(binding: u32, stride: u32, byte_offset: u32) -> Resource {
    Resource {
        kind: ResourceKind::Buffer { stride },
        loc: ResourceLoc::Table {
            table_sgpr: 0,
            byte_offset,
        },
        set: 0,
        binding,
    }
}

fn cs_cfg(p: &super::test_programs::Program) -> TranslateConfig {
    let mut c = TranslateConfig::new(Stage::Compute, wave_of(p));
    c.local_size = [64, 1, 1];
    c.sgprs = vec![(2, SgprInit::WorkgroupId(0))];
    c.vgprs = vec![(0, VgprInit::LocalInvocationId(0))];
    c.resources = vec![buffer_table(0, 0, 0)];
    c
}

/// Compute à 8 user-SGPR (s0..s7), `WorkgroupId` en s8, tables inférées par l'usage ;
/// `ptr` = pointeur de buffer déclaré (paire de SGPR).
fn infer_cfg(p: &super::test_programs::Program, ptr: Option<u8>) -> TranslateConfig {
    let mut c = TranslateConfig::new(Stage::Compute, wave_of(p));
    c.local_size = [64, 1, 1];
    c.user_data_binding = Some((0, 500));
    c.sgprs = (0..8u8)
        .map(|k| (k, SgprInit::UserData(u32::from(k))))
        .collect();
    c.sgprs.push((8, SgprInit::WorkgroupId(0)));
    c.vgprs = vec![(0, VgprInit::LocalInvocationId(0))];
    if let Some(sgpr) = ptr {
        c.resources = vec![Resource {
            kind: ResourceKind::Buffer { stride: 4 },
            loc: ResourceLoc::Pointer(sgpr),
            set: 0,
            binding: 1,
        }];
    }
    c.infer_tables = Some(InferTables {
        set: 0,
        first_binding_base: 1000,
        binding_span: 4096,
        buffer_stride: 4,
    });
    c
}

fn config_for(p: &super::test_programs::Program) -> TranslateConfig {
    match p.name {
        "vs_passthrough" | "vs_uv_passthrough" => {
            let mut c = TranslateConfig::new(Stage::Vertex, WaveSize::W32);
            c.vgprs = vec![(0, VgprInit::VertexId)];
            c.resources = vec![buffer_table(0, 0, 0)];
            c
        }
        "vs_tbuffer_fetch" => {
            let mut c = TranslateConfig::new(Stage::Vertex, WaveSize::W32);
            c.vgprs = vec![(0, VgprInit::VertexId)];
            c.resources = vec![buffer_table(0, 16, 0)];
            c
        }
        "vs_constants_sbuffer" => {
            let mut c = TranslateConfig::new(Stage::Vertex, WaveSize::W32);
            c.resources = vec![Resource {
                kind: ResourceKind::Buffer { stride: 0 },
                loc: ResourceLoc::Sgprs(4),
                set: 0,
                binding: 1,
            }];
            c
        }
        "ps_const_color" | "ps_kill" => TranslateConfig::new(Stage::Fragment, WaveSize::W32),
        "ps_mimg_ext" => {
            let mut c = TranslateConfig::new(Stage::Fragment, WaveSize::W32);
            let r = |kind, binding, off| Resource {
                kind,
                loc: ResourceLoc::Table {
                    table_sgpr: 0,
                    byte_offset: off,
                },
                set: 0,
                binding,
            };
            c.resources = vec![
                r(ResourceKind::Image, 1, 0),
                r(ResourceKind::Sampler, 2, 0x20),
                r(ResourceKind::Image, 3, 0x30),
                r(ResourceKind::Image, 4, 0x50),
                r(ResourceKind::Image, 5, 0x70),
                r(ResourceKind::Image, 6, 0x90),
            ];
            c
        }
        "cs_infer_tables" | "cs_reuse_regs" | "err_range_overlap" => infer_cfg(p, None),
        "err_ptr_used_as_table" => infer_cfg(p, Some(2)),
        "cs_store_2d"
        | "cs_store_2darray"
        | "cs_store_3d"
        | "cs_store_u32_2d"
        | "cs_storage_rw_2d"
        | "cs_storage_atomic_2d" => {
            let mut c = cs_cfg(p);
            c.resources = vec![Resource {
                kind: ResourceKind::Image,
                loc: ResourceLoc::Table {
                    table_sgpr: 0,
                    byte_offset: 0,
                },
                set: 0,
                binding: 1,
            }];
            c
        }
        "cs_table_x16"
        | "cs_table_images"
        | "err_dynamic_base"
        | "err_dynamic_soffset"
        | "err_not_loaded"
        | "err_split_descriptor" => {
            let mut c = cs_cfg(p);
            c.resources.clear();
            c.tables = vec![DescriptorTable {
                sgpr: 0,
                set: 0,
                binding_base: 0,
                buffer_stride: 0,
            }];
            c
        }
        "ps_table_views" => {
            let mut c = TranslateConfig::new(Stage::Fragment, WaveSize::W32);
            c.tables = vec![DescriptorTable {
                sgpr: 0,
                set: 0,
                binding_base: 10,
                buffer_stride: 16,
            }];
            c
        }
        "ps_texture" => {
            let mut c = TranslateConfig::new(Stage::Fragment, WaveSize::W32);
            c.resources = vec![
                Resource {
                    kind: ResourceKind::Image,
                    loc: ResourceLoc::Table {
                        table_sgpr: 0,
                        byte_offset: 0,
                    },
                    set: 0,
                    binding: 0,
                },
                Resource {
                    kind: ResourceKind::Sampler,
                    loc: ResourceLoc::Table {
                        table_sgpr: 0,
                        byte_offset: 0x20,
                    },
                    set: 0,
                    binding: 1,
                },
            ];
            c
        }
        "cs_global_mem" => {
            let mut c = cs_cfg(p);
            c.user_data_binding = Some((0, 1));
            c.sgprs = vec![(2, SgprInit::UserData(0)), (3, SgprInit::UserData(1))];
            c.resources.clear();
            c
        }
        "cs_ds_battery_w32" | "cs_ds_battery_w64" => {
            let mut c = cs_cfg(p);
            c.lds_dwords = 1024;
            c
        }
        "cs_bounds" => {
            let mut c = cs_cfg(p);
            let r = |binding, off| Resource {
                kind: ResourceKind::Buffer { stride: 0 },
                loc: ResourceLoc::Table {
                    table_sgpr: 0,
                    byte_offset: off,
                },
                set: 0,
                binding,
            };
            c.resources = vec![r(0, 0), r(1, 0x10)];
            c.buffer_sizes = vec![(0, 0, 128)];
            c
        }
        "cs_mimg_battery" => {
            let mut c = cs_cfg(p);
            let r = |kind, binding, off| Resource {
                kind,
                loc: ResourceLoc::Table {
                    table_sgpr: 0,
                    byte_offset: off,
                },
                set: 0,
                binding,
            };
            c.resources = vec![
                r(ResourceKind::Buffer { stride: 0 }, 0, 0),
                r(ResourceKind::Image, 4, 0x20),
                r(ResourceKind::Sampler, 5, 0x40),
                r(ResourceKind::Image, 6, 0x60),
                r(ResourceKind::Image, 7, 0x80),
            ];
            c
        }
        "cs_lds_barrier" => {
            let mut c = cs_cfg(p);
            c.lds_dwords = 64;
            c
        }
        _ => cs_cfg(p),
    }
}

/// Parcourt le module : (capacités, opcodes présents).
fn scan(words: &[u32]) -> (BTreeSet<u32>, BTreeSet<u16>) {
    let (mut caps, mut ops) = (BTreeSet::new(), BTreeSet::new());
    let mut i = 5;
    while i < words.len() {
        let wc = (words[i] >> 16) as usize;
        let op = (words[i] & 0xFFFF) as u16;
        assert!(wc > 0, "instruction SPIR-V de longueur nulle");
        if op == 17 {
            caps.insert(words[i + 1]);
        }
        ops.insert(op);
        i += wc;
    }
    (caps, ops)
}

/// Valide le module avec `spirv-val --target-env vulkan1.1`. Retourne `false` si l'outil manque.
fn spirv_val(words: &[u32], name: &str) -> bool {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sb_rdna2_{}_{n}_{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("m.spv");
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    std::fs::File::create(&path)
        .unwrap()
        .write_all(&bytes)
        .unwrap();
    let out = Command::new("spirv-val")
        .arg("--target-env")
        .arg("vulkan1.1")
        .arg(&path)
        .output();
    let ok = match out {
        Ok(o) => {
            assert!(
                o.status.success(),
                "spirv-val a rejeté {name} :\n{}",
                String::from_utf8_lossy(&o.stderr)
            );
            true
        }
        Err(_) => {
            eprintln!("spirv-val introuvable : validation de {name} ignorée");
            false
        }
    };
    let _ = std::fs::remove_dir_all(&dir);
    ok
}

fn translate(name: &str) -> TranslatedProgram {
    let p = program(name);
    let t = translate_program(p.words, &config_for(p)).unwrap_or_else(|e| panic!("{name}: {e}"));
    spirv_val(&t.words, name);
    t
}

#[test]
fn every_program_translates_and_validates() {
    for p in PROGRAMS.iter().filter(|p| !p.name.starts_with("err_")) {
        translate(p.name);
    }
}

#[test]
fn vs_passthrough_has_position_param_and_buffer_binding() {
    let t = translate("vs_passthrough");
    assert_eq!(t.info.vs_params, vec![0]);
    assert!(t.info.bindings.contains(&BindingUse {
        set: 0,
        binding: 0,
        kind: "storage_buffer"
    }));
    assert!(
        !t.info.uses_exec_mask,
        "VS linéaire : pas de prédication EXEC"
    );
    let (caps, ops) = scan(&t.words);
    assert!(
        !caps.contains(&64),
        "pas de capacité ballot sans EXEC modifié"
    );
    assert!(!ops.contains(&246), "code linéaire : pas de boucle");
    assert_eq!(t.info.blocks, 1);
}

#[test]
fn vs_constants_come_from_scalar_buffer_loads() {
    let t = translate("vs_constants_sbuffer");
    assert_eq!(
        t.info.bindings,
        vec![BindingUse {
            set: 0,
            binding: 1,
            kind: "storage_buffer"
        }]
    );
}

#[test]
fn vs_tbuffer_fetch_uses_idxen_stride() {
    translate("vs_tbuffer_fetch");
}

#[test]
fn ps_constant_color_writes_mrt0() {
    let t = translate("ps_const_color");
    assert_eq!(t.info.mrts, vec![0]);
    assert!(t.info.ps_attrs.is_empty());
    assert!(t.info.bindings.is_empty());
    assert!(!t.info.writes_depth);
}

#[test]
fn ps_texture_binds_image_and_sampler() {
    let t = translate("ps_texture");
    assert_eq!(t.info.ps_attrs, vec![0]);
    assert_eq!(t.info.mrts, vec![0]);
    let kinds: Vec<&str> = t.info.bindings.iter().map(|b| b.kind).collect();
    assert!(
        kinds.contains(&"sampled_image") && kinds.contains(&"sampler"),
        "{kinds:?}"
    );
    let (_, ops) = scan(&t.words);
    assert!(
        ops.contains(&87),
        "OpImageSampleImplicitLod attendu dans un PS"
    );
}

#[test]
fn ps_kill_ends_with_opkill() {
    let t = translate("ps_kill");
    assert!(t.info.uses_exec_mask);
    let (caps, ops) = scan(&t.words);
    assert!(ops.contains(&252), "OpKill attendu après v_cmpx");
    assert!(caps.contains(&64), "ballot (EXEC explicite)");
}

#[test]
fn cs_write_buffer_is_linear_and_has_local_size() {
    let t = translate("cs_write_buffer");
    assert_eq!(t.info.blocks, 1);
    assert!(!t.info.uses_exec_mask);
    // OpExecutionMode LocalSize 64 1 1
    let w = &t.words;
    let mut found = false;
    let mut i = 5;
    while i < w.len() {
        let (wc, op) = ((w[i] >> 16) as usize, w[i] & 0xFFFF);
        if op == 16 && w[i + 2] == 17 {
            found = (w[i + 3], w[i + 4], w[i + 5]) == (64, 1, 1);
        }
        i += wc;
    }
    assert!(found, "LocalSize 64 1 1");
}

#[test]
fn divergent_programs_model_exec_explicitly() {
    for name in ["cs_divergent_w32", "cs_divergent_w64"] {
        let t = translate(name);
        assert!(t.info.uses_exec_mask, "{name}");
        let (caps, ops) = scan(&t.words);
        assert!(
            caps.contains(&61) && caps.contains(&64),
            "{name}: GroupNonUniform + Ballot"
        );
        assert!(ops.contains(&339), "{name}: OpGroupNonUniformBallot");
        assert!(
            ops.contains(&247),
            "{name}: régions gardées par EXEC (OpSelectionMerge)"
        );
        assert!(
            ops.contains(&251),
            "{name}: s_cbranch_execz => machine à pc"
        );
    }
}

#[test]
fn loops_use_the_pc_state_machine() {
    let t = translate("cs_scalar_loop");
    let (_, ops) = scan(&t.words);
    assert!(ops.contains(&246) && ops.contains(&251));
    assert_eq!(t.info.blocks, 3);
    let t = translate("cs_divergent_loop");
    assert!(t.info.uses_exec_mask);
}

#[test]
fn lds_program_declares_workgroup_memory_and_barrier() {
    let t = translate("cs_lds_barrier");
    let (_, ops) = scan(&t.words);
    assert!(ops.contains(&224), "OpControlBarrier");
}

#[test]
fn valu_modifiers_and_carry_ops_validate() {
    let t = translate("cs_valu_mods");
    assert!(!t.info.uses_exec_mask);
    let (caps, ops) = scan(&t.words);
    assert!(
        caps.contains(&64),
        "v_cmp/v_add_co écrivent des masques via ballot"
    );
    assert!(ops.contains(&339));
}

#[test]
fn atomics_translate_to_spirv_atomics() {
    let t = translate("cs_atomic_add");
    let (_, ops) = scan(&t.words);
    assert!(ops.contains(&234), "OpAtomicIAdd");
}

#[test]
fn deterministic_output() {
    let p = program("cs_write_buffer");
    let a = translate_program(p.words, &config_for(p)).unwrap().words;
    let b = translate_program(p.words, &config_for(p)).unwrap().words;
    assert_eq!(a, b);
}

// ------------------------------------------------------------------ erreurs

const ENDPGM: u32 = 0xBF81_0000;

fn single(text: &str, wave: u8) -> Vec<u32> {
    let v = super::test_vectors::VECTORS
        .iter()
        .find(|v| v.text == text && v.wave == wave)
        .unwrap_or_else(|| panic!("vecteur {text}"));
    let mut w = v.words.to_vec();
    w.push(ENDPGM);
    w
}

#[test]
fn unsupported_instruction_is_reported_by_name() {
    let w = single("v_cubeid_f32 v0, v1, v2, v3", 32);
    let cfg = TranslateConfig::new(Stage::Compute, WaveSize::W32);
    match translate_program(&w, &cfg) {
        Err(TranslateError::Unsupported(n)) => assert_eq!(n, "v_cubeid_f32"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn unresolved_descriptor_is_an_error_not_a_guess() {
    let w = single("buffer_load_dword v0, v1, s[4:7], 0 offen", 32);
    let cfg = TranslateConfig::new(Stage::Compute, WaveSize::W32);
    assert!(matches!(
        translate_program(&w, &cfg),
        Err(TranslateError::Unresolved(_))
    ));
}

#[test]
fn config_errors_are_detected() {
    let w = [ENDPGM];
    let mut cfg = TranslateConfig::new(Stage::Compute, WaveSize::W32);
    cfg.sgprs = vec![(2, SgprInit::UserData(0))];
    assert!(matches!(
        translate_program(&w, &cfg),
        Err(TranslateError::Config(_))
    ));
    // VS sans export de position
    let cfg = TranslateConfig::new(Stage::Vertex, WaveSize::W32);
    assert!(matches!(
        translate_program(&w, &cfg),
        Err(TranslateError::Config(_))
    ));
    // WorkgroupId hors CS
    let mut cfg = TranslateConfig::new(Stage::Fragment, WaveSize::W32);
    cfg.sgprs = vec![(2, SgprInit::WorkgroupId(0))];
    assert!(matches!(
        translate_program(&w, &cfg),
        Err(TranslateError::Config(_))
    ));
}

#[test]
fn user_data_buffer_initialises_sgprs() {
    let mut cfg = TranslateConfig::new(Stage::Compute, WaveSize::W32);
    cfg.user_data_binding = Some((0, 7));
    cfg.sgprs = vec![(0, SgprInit::UserData(3)), (1, SgprInit::Constant(5))];
    let t = translate_program(&[ENDPGM], &cfg).unwrap();
    assert!(spirv_val(&t.words, "user_data") || true);
    assert_eq!(
        t.info.bindings,
        vec![BindingUse {
            set: 0,
            binding: 7,
            kind: "storage_buffer"
        }]
    );
}

#[test]
fn cfg_and_decode_errors_propagate() {
    let cfg = TranslateConfig::new(Stage::Compute, WaveSize::W32);
    assert!(matches!(
        translate_program(&[0xBF80_0000], &cfg),
        Err(TranslateError::Cfg(_))
    ));
    assert!(matches!(
        translate_program(&[0xEC00_0000, 0], &cfg),
        Err(TranslateError::Decode(_))
    ));
}

#[test]
fn saveexec_b64_translates_in_wave32() {
    let w = single("s_and_saveexec_b64 s[0:1], vcc", 64);
    let cfg = TranslateConfig::new(Stage::Compute, WaveSize::W32);
    assert!(translate_program(&w, &cfg).is_ok());
}

#[test]
fn programs_decode_back_to_their_asm_source() {
    for p in PROGRAMS {
        let w = wave_of(p);
        let decoded = decode_stream(p.words, w).unwrap();
        let got: Vec<&str> = decoded.iter().map(|d| d.inst.base_name()).collect();
        let want: Vec<&str> = p
            .asm
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.ends_with(':') && !l.starts_with(';'))
            .filter_map(|l| l.split_whitespace().next())
            .map(|m| {
                m.trim_end_matches("_e64")
                    .trim_end_matches("_e32")
                    .trim_end_matches("_dpp")
                    .trim_end_matches("_sdwa")
            })
            .collect();
        assert_eq!(got, want, "{} : mnémoniques décodés != source asm", p.name);
    }
}

// ------------------------------------------------------------------ couverture mesurée

/// Config générique : V# en s[4:7], T# en s[8:15], S# en s[16:19], LDS de 64 dwords.
fn coverage_cfg(stage: Stage) -> TranslateConfig {
    let mut c = TranslateConfig::new(stage, WaveSize::W32);
    c.lds_dwords = 64;
    let r = |kind, first, binding| Resource {
        kind,
        loc: ResourceLoc::Sgprs(first),
        set: 0,
        binding,
    };
    c.resources = vec![
        r(ResourceKind::Buffer { stride: 16 }, 4, 0),
        r(ResourceKind::Image, 8, 1),
        r(ResourceKind::Sampler, 16, 2),
    ];
    c
}

/// Vrai si au moins une configuration (stage, taille de vague, variante de sources) accepte
/// l'instruction (toute erreur autre que `Unsupported` signifie « mnémonique implémenté,
/// contexte manquant »). `None` si l'instruction n'est pas décodable.
fn is_implemented(variants: &[Vec<u32>]) -> Option<bool> {
    let mut decodable = false;
    for words in variants {
        let mut w = words.clone();
        w.push(ENDPGM);
        for wave in [WaveSize::W32, WaveSize::W64] {
            if decode_stream(&w, wave).is_err() {
                continue;
            }
            decodable = true;
            for stage in [Stage::Compute, Stage::Fragment, Stage::Vertex] {
                let mut cfg = coverage_cfg(stage);
                cfg.wave = wave;
                match translate_program(&w, &cfg) {
                    Err(TranslateError::Unsupported(_)) => {}
                    _ => return Some(true),
                }
            }
        }
    }
    decodable.then_some(false)
}

#[test]
fn translator_coverage_report() {
    use super::tables::*;
    // (famille, table, constructeur de dwords)
    type Mk = fn(u16, &str) -> Vec<Vec<u32>>;
    type Family<'a> = (&'a str, &'a [(u16, &'a str, &'a str)], Mk);
    let fams: Vec<Family<'_>> = vec![
        ("SOP2", SOP2, |op, _| {
            vec![vec![
                0x8000_0000 | u32::from(op) << 23 | 4 << 16 | 12 << 8 | 8,
            ]]
        }),
        ("SOP1", SOP1, |op, _| {
            vec![vec![0xBE80_0000 | 4 << 16 | u32::from(op) << 8 | 8]]
        }),
        ("SOPC", SOPC, |op, _| {
            vec![vec![0xBF00_0000 | u32::from(op) << 16 | 12 << 8 | 8]]
        }),
        ("SOPK", SOPK, |op, _| {
            vec![vec![0xB000_0000 | u32::from(op) << 23 | 4 << 16 | 0x10]]
        }),
        ("SOPP", SOPP, |op, _| {
            vec![vec![0xBF80_0000 | u32::from(op) << 16]]
        }),
        ("VOP2", VOP2, |op, sh| {
            let mut v = vec![u32::from(op) << 25 | 2 << 17 | 3 << 9 | 257];
            if sh.contains('K') {
                v.push(0x3f80_0000);
            }
            vec![v]
        }),
        ("VOP1", VOP1, |op, _| {
            vec![vec![0x7E00_0000 | 2 << 17 | u32::from(op) << 9 | 257]]
        }),
        ("VOPC", VOPC, |op, _| {
            vec![vec![0x7C00_0000 | u32::from(op) << 17 | 3 << 9 | 257]]
        }),
        ("VOP3", VOP3, |op, sh| {
            let sdst = if sh.contains('E') { 8 << 8 } else { 0 };
            let w0 = 0xD400_0000 | u32::from(op) << 16 | 2 | sdst;
            // sources VGPR, puis sources SGPR (masques de lanes, v_readlane...)
            vec![
                vec![w0, 257 | 258 << 9 | 259 << 18],
                vec![w0, 8 | 10 << 9 | 12 << 18],
            ]
        }),
        ("VOP3P", VOP3P, |op, _| {
            vec![vec![
                0xCC00_0000 | u32::from(op) << 16 | 2,
                257 | 258 << 9 | 259 << 18,
            ]]
        }),
        ("FLAT", FLAT, |op, _| {
            vec![vec![
                0xDC00_0000 | u32::from(op) << 18 | 1 << 16,
                1 | 2 << 8 | 0x7D << 16 | 3 << 24,
            ]]
        }),
        ("GLOBAL", GLOBAL, |op, _| {
            vec![vec![
                0xDC00_0000 | u32::from(op) << 18 | 2 << 14 | 1 << 16,
                1 | 2 << 8 | 0x7D << 16 | 3 << 24,
            ]]
        }),
        ("SCRATCH", SCRATCH, |op, _| {
            vec![vec![
                0xDC00_0000 | u32::from(op) << 18 | 1 << 14 | 1 << 16,
                1 | 2 << 8 | 0x7D << 16 | 3 << 24,
            ]]
        }),
        ("DS", DS, |op, _| {
            vec![vec![
                0xD800_0000 | u32::from(op) << 18,
                1 | 2 << 8 | 3 << 16 | 4 << 24,
            ]]
        }),
        ("MUBUF", MUBUF, |op, _| {
            vec![vec![
                0xE000_0000 | u32::from(op) << 18 | 0x1000,
                1 | 2 << 8 | 1 << 16 | 128 << 24,
            ]]
        }),
        ("MTBUF", MTBUF, |op, _| {
            vec![vec![
                0xE800_0000 | u32::from(op & 7) << 16 | 0x1000 | 22 << 19,
                1 | 2 << 8 | 1 << 16 | u32::from(op >> 3) << 21 | 128 << 24,
            ]]
        }),
        ("SMEM", SMEM, |op, _| {
            vec![vec![
                0xF400_0000 | u32::from(op) << 18 | 12 << 6 | 4,
                0x10 | 0x7D << 25,
            ]]
        }),
        ("MIMG", MIMG, |op, _| {
            vec![vec![
                0xF000_0000 | u32::from(op & 0x7F) << 18 | u32::from(op >> 7) | 1 << 3 | 0xF << 8,
                4 | 2 << 16 | 4 << 21,
            ]]
        }),
        ("VINTRP", VINTRP, |op, _| {
            vec![vec![0xC800_0000 | u32::from(op) << 16 | 2 << 18]]
        }),
    ];
    let (mut total, mut ok) = (0usize, 0usize);
    let mut lines = Vec::new();
    for (name, table, mk) in fams {
        let (mut t, mut s) = (0usize, 0usize);
        let mut missing = Vec::new();
        for &(op, mn, shape) in table {
            let words = mk(op, shape);
            // branchements : traités par le CFG, pas par translate_inst
            if mn == "s_branch" || mn.starts_with("s_cbranch_") || mn == "s_endpgm" {
                t += 1;
                s += 1;
                continue;
            }
            match is_implemented(&words) {
                Some(true) => {
                    t += 1;
                    s += 1;
                }
                Some(false) => {
                    t += 1;
                    missing.push(mn);
                }
                None => {}
            }
        }
        lines.push(format!("{name:7} {s:4}/{t:4} opcodes traduits"));
        eprintln!("[{name}] non traduits : {}", missing.join(" "));
        total += t;
        ok += s;
    }
    eprintln!("{}\nTOTAL   {ok}/{total}", lines.join("\n"));
    assert!(ok >= 700, "régression de couverture : {ok}/{total}");
}

#[test]
fn ps_mimg_variants_translate_and_validate() {
    let t = translate("ps_mimg_ext");
    let (caps, ops) = scan(&t.words);
    for (op, what) in [
        (87, "ImageSampleImplicitLod"),
        (89, "ImageSampleDrefImplicitLod"),
        (96, "ImageGather"),
        (97, "ImageDrefGather"),
        (105, "ImageQueryLod"),
        (95, "ImageFetch"),
    ] {
        assert!(ops.contains(&op), "{what} attendu");
    }
    assert!(caps.contains(&50), "ImageQuery (get_lod, offset émulé)");
    assert!(caps.contains(&42), "MinLod (_cl)");
    assert!(caps.contains(&25), "ImageGatherExtended (gather _o)");
    let sampled = t
        .info
        .bindings
        .iter()
        .filter(|b| b.kind == "sampled_image")
        .count();
    assert_eq!(sampled, 5, "2D, 3D, cube, 1D array, MSAA");
}

fn tb(t: &TranslatedProgram) -> Vec<(u32, &'static str, u32)> {
    t.info
        .table_bindings
        .iter()
        .map(|b| (b.byte_offset, b.kind, b.binding))
        .collect()
}

#[test]
fn table_x16_with_constant_pointer_offsets_gives_one_binding_per_entry() {
    let t = translate("cs_table_x16");
    let mut got = tb(&t);
    got.sort_unstable();
    let want: Vec<(u32, &str, u32)> = [
        (0x00, 0),
        (0x10, 1),
        (0x20, 2),
        (0x30, 3),
        (0x50, 5),
        (0x60, 6),
        (0x70, 7),
        (0x80, 8),
    ]
    .iter()
    .map(|&(o, b)| (o, "storage_buffer", b))
    .collect();
    assert_eq!(
        got, want,
        "0x80 chargé deux fois (x16 puis x4) : une seule liaison"
    );
    assert!(
        t.info
            .table_bindings
            .iter()
            .all(|b| b.table_sgpr == 0 && b.set == 0)
    );
}

#[test]
fn table_with_2d_array_3d_cube_images_samplers_and_buffers() {
    let t = translate("ps_table_views");
    let mut got = tb(&t);
    got.sort_unstable();
    assert_eq!(
        got,
        vec![
            (0x00, "sampler", 10),
            (0x10, "sampled_image", 11),
            (0x30, "sampled_image", 13),
            (0x50, "sampled_image", 15),
            (0x70, "sampled_image", 17),
            (0x90, "storage_buffer", 19),
        ]
    );
    let mut keys: Vec<(u32, u32)> = t.info.bindings.iter().map(|b| (b.set, b.binding)).collect();
    keys.sort_unstable();
    keys.dedup();
    assert_eq!(keys.len(), t.info.bindings.len(), "liaisons uniques");
}

fn tr_err(name: &str) -> String {
    let p = program(name);
    match translate_program(p.words, &config_for(p)) {
        Err(e) => e.to_string(),
        Ok(_) => panic!("{name} devrait échouer"),
    }
}

#[test]
fn unresolved_resources_explain_why() {
    let e = tr_err("err_dynamic_base");
    assert!(
        e.contains("s_load_dwordx4") && e.contains("s_add_u32"),
        "{e}"
    );
    assert!(e.contains("s[8:9]") && e.contains("tables : s[0:1]"), "{e}");
    let e = tr_err("err_dynamic_soffset");
    assert!(
        e.contains("s_load_dwordx4") && e.contains("non constant"),
        "{e}"
    );
    let e = tr_err("err_not_loaded");
    assert!(
        e.contains("V#") && e.contains("s[16:19]") && e.contains("jamais chargé"),
        "{e}"
    );
    let e = tr_err("err_split_descriptor");
    assert!(e.contains("contigus") && e.contains("s[0:1]"), "{e}");
}

#[test]
fn tables_are_inferred_by_usage_in_first_use_order() {
    let t = translate("cs_infer_tables");
    let tabs: Vec<(u8, u32)> = t
        .info
        .inferred_tables
        .iter()
        .map(|d| (d.sgpr, d.binding_base))
        .collect();
    assert_eq!(tabs, vec![(4, 1000), (6, 1000 + 4096)]);
    let mut got: Vec<(u8, u32, &str)> = t
        .info
        .table_bindings
        .iter()
        .map(|b| (b.table_sgpr, b.byte_offset, b.kind))
        .collect();
    got.sort_unstable();
    assert_eq!(
        got,
        vec![
            (4, 0x10, "storage_buffer"),
            (4, 0x30, "storage_buffer"),
            (6, 0x10, "storage_buffer"),
        ]
    );
    // déterminisme : deux traductions donnent la même découverte
    let u = translate("cs_infer_tables");
    assert_eq!(t.info.inferred_tables, u.info.inferred_tables);
    assert_eq!(t.info.table_bindings, u.info.table_bindings);
}

#[test]
fn inference_is_off_without_config_and_never_touches_declared_pointers() {
    let p = program("cs_infer_tables");
    let mut c = infer_cfg(p, None);
    c.infer_tables = None;
    let e = translate_program(p.words, &c).expect_err("sans inférence");
    assert!(e.to_string().contains("ni pointeur"), "{e}");
    // s[4:5] déclaré pointeur : jamais table
    let mut c = infer_cfg(p, Some(4));
    c.resources.push(Resource {
        kind: ResourceKind::Buffer { stride: 4 },
        loc: ResourceLoc::Pointer(6),
        set: 0,
        binding: 2,
    });
    let e = translate_program(p.words, &c);
    assert!(
        e.is_err() || e.as_ref().is_ok_and(|t| t.info.inferred_tables.is_empty()),
        "pointeurs déclarés intacts"
    );
}

#[test]
fn mixed_type_overlap_names_both_instructions_and_ranges() {
    let p = program("err_range_overlap");
    let e = translate_program(p.words, &config_for(p))
        .expect_err("T# [0,0x20) et V# [0x10,0x20)")
        .to_string();
    assert!(
        e.contains("V#") && e.contains("T#") && e.contains("0x10..0x20") && e.contains("0x0..0x20"),
        "{e}"
    );
    assert!(
        e.contains("buffer_load_dword") && e.contains("image_load"),
        "{e}"
    );
}

#[test]
fn register_reuse_with_different_entry_types_is_not_confused() {
    // s[12:15] : S# (0x20) puis V# (0x30) — plages disjointes, deux entrées distinctes.
    let t = translate("cs_reuse_regs");
    let mut got = tb(&t);
    got.sort_unstable();
    assert_eq!(
        got,
        vec![
            (0x00, "sampled_image", 1000),
            (0x20, "sampler", 1002),
            (0x30, "storage_buffer", 1003),
        ]
    );
}

#[test]
fn failed_pointer_load_reports_only_the_initial_cause() {
    let p = program("err_ptr_used_as_table");
    let e = translate_program(p.words, &config_for(p))
        .expect_err("x16 depuis un pointeur de buffer utilisé comme T#")
        .to_string();
    assert!(
        e.contains("pointeur de buffer déclaré s[2:3]") && e.contains("s_load_dwordx16"),
        "{e}"
    );
    assert!(!e.contains("écrit en dernier"), "{e}");
}

#[test]
fn storage_image_programs_translate_and_validate() {
    for name in [
        "cs_store_2d",
        "cs_store_2darray",
        "cs_store_3d",
        "cs_store_u32_2d",
        "cs_storage_rw_2d",
        "cs_storage_atomic_2d",
    ] {
        let t = translate(name);
        assert!(
            t.info
                .bindings
                .iter()
                .any(|b| b.kind == "storage_image" && b.binding == 1),
            "{name} : liaison storage_image attendue : {:?}",
            t.info.bindings
        );
    }
}

#[test]
fn dynamic_idxen_stride_binds_user_data_and_validates() {
    let p = program("vs_tbuffer_fetch");
    let mut cfg = config_for(p);
    cfg.user_data_binding = Some((0, 0));
    cfg.dynamic_stride_base = Some(32);
    let t = translate_program(p.words, &cfg).expect("traduction idxen dynamique");
    assert!(spirv_val(&t.words, "dynamic_idxen_stride") || true);
    assert!(
        t.info.bindings.iter().any(|b| b.set == 0 && b.binding == 0),
        "user_data_binding attendu pour les strides dynamiques : {:?}",
        t.info.bindings
    );
}

/// Instructions RDNA 2 utilisées par le décodeur vidéo Bink du titre (compute)
/// et par ses pixel shaders : sans elles, les pipelines tombent en repli et les
/// textures décodées restent vides.
#[test]
fn bink_decoder_wave_and_bitfield_ops_translate_and_validate() {
    // s_mov_b32 s0, 0x00010001 ; s_mov_b32 s1, 0x00010001
    // s_bfm_b64 s[2:3], 7, 9 ; v_mov_b32 v0, ... ; v_mov_b32 v1, ...
    // v_swap_b32 v0, v1 ; v_permlane16_b32 v2, v0, s0, s1
    // v_permlanex16_b32 v3, v2, s0, s1 ; s_endpgm
    let words: &[u32] = &[
        0xbe80_03ff,
        0x0001_0001,
        0xbe81_03ff,
        0x0001_0001,
        0x9282_8987,
        0x7e00_02ff,
        0x1234_5678,
        0x7e02_02ff,
        0x9abc_def0,
        0x7e00_cb01,
        0xd777_0002,
        0x0004_0100,
        0xd778_0003,
        0x0004_0102,
        0xbf81_0000,
    ];
    let mut cfg = TranslateConfig::new(Stage::Compute, WaveSize::W32);
    cfg.local_size = [64, 1, 1];
    let t = translate_program(words, &cfg).expect("traduction des opérations Bink");
    let (caps, ops) = scan(&t.words);
    assert!(caps.contains(&65), "GroupNonUniformShuffle attendu");
    assert!(ops.contains(&345), "OpGroupNonUniformShuffle attendu");
    spirv_val(&t.words, "bink_wave_ops");
}

/// `image_gather4_lz` doit être traduit comme un gather à dérivées implicites
/// (Vulkan n'expose pas de gather à LOD explicite).
#[test]
fn gather4_lz_uses_implicit_lod_gather() {
    // PS minimal : image_gather4_lz v[4:7], v[0:1], s[8:15], s[16:19] dmask:0x1
    let words: &[u32] = &[
        0x7e00_0280, // v_mov_b32 v0, 0
        0x7e02_0280, // v_mov_b32 v1, 0
        0xf11c_0108, // image_gather4_lz v[4:7], v[0:1], s[8:15], s[16:19]
        0x0082_0400,
        0xbf81_0000,
    ];
    let mut cfg = TranslateConfig::new(Stage::Fragment, WaveSize::W32);
    cfg.resources = vec![
        Resource {
            kind: ResourceKind::Image,
            loc: ResourceLoc::Sgprs(8),
            set: 0,
            binding: 1,
        },
        Resource {
            kind: ResourceKind::Sampler,
            loc: ResourceLoc::Sgprs(16),
            set: 0,
            binding: 2,
        },
    ];
    let t = translate_program(words, &cfg).expect("traduction gather4_lz");
    assert!(scan(&t.words).1.contains(&96), "OpImageGather attendu");
    spirv_val(&t.words, "gather4_lz");
}

/// `s_bitreplicate_b64_b32` et les `*_saveexec_b64` émis en wave32 par le
/// décodeur Bink (masque de quads → masque de pixels, puis masques EXEC).
#[test]
fn bink_scalar_mask_ops_translate_and_validate() {
    let words: &[u32] = &[
        0xbe80_03ff,
        0x1234_5678, // s_mov_b32 s0, 0x12345678
        0xbe82_3b00, // s_bitreplicate_b64_b32 s[2:3], s0
        0x9284_8987, // s_bfm_b64 s[4:5], 7, 9
        0xbe86_0390, // s_mov_b32 s6, 16
        0xbe87_0380, // s_mov_b32 s7, 0
        0xbe88_03c1, // s_mov_b32 s8, -1
        0xbe8a_2506, // s_or_saveexec_b64 s[10:11], s[6:7]
        0xbe8c_2408, // s_and_saveexec_b64 s[12:13], s[8:9]
        0xbf81_0000,
    ];
    let mut cfg = TranslateConfig::new(Stage::Compute, WaveSize::W32);
    cfg.local_size = [64, 1, 1];
    let t = translate_program(words, &cfg).expect("traduction des masques scalaires Bink");
    spirv_val(&t.words, "bink_scalar_masks");
}
