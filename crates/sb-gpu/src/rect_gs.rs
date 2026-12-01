//! Émulation de la primitive **RECT_LIST** de console AMD (« rectangle list ») : un shader de
//! géométrie SPIR-V généré dynamiquement pour l'interface exacte des sorties du VS.
//!
//! Définition (AMD `DI_PT_RECTLIST`, utilisée par exemple par les passes de blit de RADV/radeonsi) :
//! chaque triplet de sommets décrit trois coins d'un rectangle aligné sur les axes ; le quatrième
//! coin est extrapolé. **L'ordre des trois coins n'est pas garanti** (certains titres envoient
//! `(0,0), (0,H), (W,H)` : le coin à angle droit est alors `v1`). Le GS **détecte donc le pivot** `p`,
//! le coin adjacent aux deux autres : en espace écran (`x/w`, `y/w`), c'est le sommet pour lequel
//! `|(a−p)·(b−p)|` est minimal (angle droit ; égalité : indice le plus bas). Si un `w <= 0` (ou
//! NaN) rend le calcul indéfini, le pivot retombe sur `v0`. Avec `a` et `b` les deux autres sommets
//! dans leur ordre d'origine, il émet le `triangle_strip` `p, a, b, c` avec `c = a + b − p` pour
//! **toutes** les sorties du VS (`Position` et varyings) ; les varyings entiers / `flat` sont
//! copiés du pivot. La sélection se fait par `OpSelect` (aucun branchement divergent).
//!
//! Le matériel ne cull pas les rectangles (pas de notion d'orientation) : le pipeline émulé
//! désactive donc le culling (voir `renderer::native`).

use crate::dxbc_to_spirv::spv::{Sc, Spv};

/// Une sortie du VS (et entrée du PS) transmise par le GS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GsVarying {
    pub location: u32,
    /// `true` : `uvec4` décoré `Flat` (copié depuis `v0`) ; `false` : `vec4` extrapolé.
    pub flat_uint: bool,
}

const OP_LOAD: u16 = 61;
const OP_STORE: u16 = 62;
const OP_ACCESS_CHAIN: u16 = 65;
const OP_FADD: u16 = 129;
const OP_COMPOSITE_CONSTRUCT: u16 = 80;
const OP_COMPOSITE_EXTRACT: u16 = 81;
const OP_SELECT: u16 = 169;
const OP_IEQUAL: u16 = 170;
const OP_FDIV: u16 = 136;
const OP_FMUL: u16 = 133;
const OP_FORD_LESS: u16 = 184;
const OP_FORD_GREATER: u16 = 186;
const OP_LOGICAL_AND: u16 = 167;
const GLSL_FABS: u32 = 4;
const GLSL_FMIN: u32 = 37;
const OP_FSUB: u16 = 131;
const OP_EMIT_VERTEX: u16 = 218;
const OP_END_PRIMITIVE: u16 = 219;
const SC_INPUT: u32 = 1;
const SC_OUTPUT: u32 = 3;

/// Génère le module SPIR-V (modèle d'exécution Geometry) pour les `varyings` donnés (triés par
/// emplacement, sans doublon). L'entrée `Position` / les sorties `Position` sont des variables
/// `BuiltIn` ; chaque varying est une variable `Location` d'entrée (tableau de 3) et de sortie.
pub fn rect_list_geometry_shader(varyings: &[GsVarying]) -> Vec<u32> {
    let mut s = Spv::new();
    s.caps.insert(2); // Geometry
    let f4 = s.ty(Sc::F32, 4);
    let u4 = s.ty(Sc::U32, 4);
    let three = s.c_u32(3);
    let mut iface = Vec::new();

    // Position (BuiltIn 0)
    let a_f4 = s.array(f4, three);
    let p_in_arr = s.ptr(SC_INPUT, a_f4);
    let pos_in = s.global_var(p_in_arr, SC_INPUT, None);
    s.decorate(pos_in, 11, &[0]);
    iface.push(pos_in);
    let p_out = s.ptr(SC_OUTPUT, f4);
    let pos_out = s.global_var(p_out, SC_OUTPUT, None);
    s.decorate(pos_out, 11, &[0]);
    iface.push(pos_out);

    // varyings : (entrée, sortie, flat)
    let mut vars: Vec<(u32, u32, bool)> = Vec::new();
    for v in varyings {
        let t = if v.flat_uint { u4 } else { f4 };
        let arr = s.array(t, three);
        let pin = s.ptr(SC_INPUT, arr);
        let pout = s.ptr(SC_OUTPUT, t);
        let vin = s.global_var(pin, SC_INPUT, None);
        let vout = s.global_var(pout, SC_OUTPUT, None);
        for x in [vin, vout] {
            s.decorate(x, 30, &[v.location]);
            if v.flat_uint {
                s.decorate(x, 14, &[]); // Flat
            }
            iface.push(x);
        }
        vars.push((vin, vout, v.flat_uint));
    }

    let main = s.id();
    s.begin_function(main);
    let ptr_in_f4 = s.ptr(SC_INPUT, f4);
    let ptr_in_u4 = s.ptr(SC_INPUT, u4);
    let idx: Vec<u32> = (0..3).map(|i| s.c_u32(i)).collect();
    let load = |s: &mut Spv, ptr_ty: u32, ty: u32, arr: u32, i: usize| {
        let p = s.emit(OP_ACCESS_CHAIN, ptr_ty, &[arr, idx[i]]);
        s.emit(OP_LOAD, ty, &[p])
    };
    let f1 = s.ty(Sc::F32, 1);
    let bool1 = s.ty(Sc::Bool, 1);
    let bool4 = s.ty(Sc::Bool, 4);
    let u1 = s.ty(Sc::U32, 1);
    let p: Vec<u32> = (0..3)
        .map(|i| load(&mut s, ptr_in_f4, f4, pos_in, i))
        .collect();
    // coordonnées écran x/w, y/w
    let zero = s.c_f32(0.0);
    let comp = |s: &mut Spv, v: u32, i: u32| s.emit(OP_COMPOSITE_EXTRACT, f1, &[v, i]);
    let mut sx = [0u32; 3];
    let mut sy = [0u32; 3];
    let mut ok: Option<u32> = None;
    for k in 0..3 {
        let (x, y, w) = (
            comp(&mut s, p[k], 0),
            comp(&mut s, p[k], 1),
            comp(&mut s, p[k], 3),
        );
        sx[k] = s.emit(OP_FDIV, f1, &[x, w]);
        sy[k] = s.emit(OP_FDIV, f1, &[y, w]);
        let pos = s.emit(OP_FORD_GREATER, bool1, &[w, zero]);
        ok = Some(match ok {
            None => pos,
            Some(prev) => s.emit(OP_LOGICAL_AND, bool1, &[prev, pos]),
        });
    }
    // |(a-p)·(b-p)| pour le candidat pivot (p, a, b)
    let abs_dot = |s: &mut Spv, pi: usize, ai: usize, bi: usize| {
        let d = |s: &mut Spv, v: &[u32; 3], i: usize| s.emit(OP_FSUB, f1, &[v[i], v[pi]]);
        let (ax, bx) = (d(s, &sx, ai), d(s, &sx, bi));
        let (ay, by) = (d(s, &sy, ai), d(s, &sy, bi));
        let xx = s.emit(OP_FMUL, f1, &[ax, bx]);
        let yy = s.emit(OP_FMUL, f1, &[ay, by]);
        let sum = s.emit(OP_FADD, f1, &[xx, yy]);
        s.glsl_op(Sc::F32, 1, GLSL_FABS, &[sum]).id
    };
    let d0 = abs_dot(&mut s, 0, 1, 2);
    let d1 = abs_dot(&mut s, 1, 0, 2);
    let d2 = abs_dot(&mut s, 2, 0, 1);
    let (c0, c1, c2) = (s.c_u32(0), s.c_u32(1), s.c_u32(2));
    let lt1 = s.emit(OP_FORD_LESS, bool1, &[d1, d0]);
    let best01 = s.emit(OP_SELECT, u1, &[lt1, c1, c0]);
    let min01 = s.glsl_op(Sc::F32, 1, GLSL_FMIN, &[d0, d1]).id;
    let lt2 = s.emit(OP_FORD_LESS, bool1, &[d2, min01]);
    let best = s.emit(OP_SELECT, u1, &[lt2, c2, best01]);
    let pivot = match ok {
        Some(ok) => s.emit(OP_SELECT, u1, &[ok, best, c0]),
        None => c0,
    };
    // conditions vectorielles (SPIR-V 1.3 : OpSelect exige une condition de même taille)
    let is0 = s.emit(OP_IEQUAL, bool1, &[pivot, c0]);
    let is1 = s.emit(OP_IEQUAL, bool1, &[pivot, c1]);
    let is2 = s.emit(OP_IEQUAL, bool1, &[pivot, c2]);
    let splat = |s: &mut Spv, c: u32| s.emit(OP_COMPOSITE_CONSTRUCT, bool4, &[c, c, c, c]);
    let (v0, v1, v2) = (splat(&mut s, is0), splat(&mut s, is1), splat(&mut s, is2));
    // pivot P ; a = premier autre sommet ; b = second autre sommet (ordre d'origine)
    let pick = |s: &mut Spv, ty: u32, v: &[u32]| {
        let t = s.emit(OP_SELECT, ty, &[v1, v[1], v[2]]);
        let pv = s.emit(OP_SELECT, ty, &[v0, v[0], t]);
        let av = s.emit(OP_SELECT, ty, &[v0, v[1], v[0]]);
        let bv = s.emit(OP_SELECT, ty, &[v2, v[1], v[2]]);
        (pv, av, bv)
    };
    let (pp, pa, pb) = pick(&mut s, f4, &p);
    let corner = |s: &mut Spv, pv: u32, av: u32, bv: u32| {
        let sum = s.emit(OP_FADD, f4, &[av, bv]);
        s.emit(OP_FSUB, f4, &[sum, pv])
    };
    let pc = corner(&mut s, pp, pa, pb);
    let mut vals: Vec<[u32; 4]> = Vec::new();
    for &(vin, _, flat) in &vars {
        if flat {
            let v: Vec<u32> = (0..3)
                .map(|i| load(&mut s, ptr_in_u4, u4, vin, i))
                .collect();
            let t = s.emit(OP_SELECT, u4, &[v1, v[1], v[2]]);
            let pv = s.emit(OP_SELECT, u4, &[v0, v[0], t]);
            vals.push([pv; 4]);
        } else {
            let v: Vec<u32> = (0..3)
                .map(|i| load(&mut s, ptr_in_f4, f4, vin, i))
                .collect();
            let (pv, av, bv) = pick(&mut s, f4, &v);
            let cv = corner(&mut s, pv, av, bv);
            vals.push([pv, av, bv, cv]);
        }
    }
    let corners = [pp, pa, pb, pc];
    for c in 0..4 {
        s.emit_void(OP_STORE, &[pos_out, corners[c]]);
        for (k, &(_, vout, _)) in vars.iter().enumerate() {
            s.emit_void(OP_STORE, &[vout, vals[k][c]]);
        }
        s.emit_void(OP_EMIT_VERTEX, &[]);
    }
    s.emit_void(OP_END_PRIMITIVE, &[]);
    s.terminate(253, &[]);
    s.end_function();
    s.set_interface(&iface);
    // Triangles (22) en entrée, TriangleStrip (29) en sortie, 4 sommets max, 1 invocation.
    s.assemble(3, main, &[vec![22], vec![29], vec![26, 4], vec![0, 1]])
}

/// Modèle de référence CPU de la règle du GS : `[p, a, b, c]` pour trois positions clip.
pub fn rect_list_reference(v: [[f32; 4]; 3]) -> [[f32; 4]; 4] {
    let scr = |q: [f32; 4]| [q[0] / q[3], q[1] / q[3]];
    let sc = [scr(v[0]), scr(v[1]), scr(v[2])];
    let ad = |p: usize, a: usize, b: usize| {
        ((sc[a][0] - sc[p][0]) * (sc[b][0] - sc[p][0])
            + (sc[a][1] - sc[p][1]) * (sc[b][1] - sc[p][1]))
            .abs()
    };
    let (d0, d1, d2) = (ad(0, 1, 2), ad(1, 0, 2), ad(2, 0, 1));
    let mut pivot = if d1 < d0 { 1 } else { 0 };
    if d2 < d0.min(d1) {
        pivot = 2;
    }
    if v.iter()
        .any(|q| q[3].partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater))
    {
        pivot = 0;
    }
    let (ai, bi) = match pivot {
        0 => (1, 2),
        1 => (0, 2),
        _ => (0, 1),
    };
    let (p, a, b) = (v[pivot], v[ai], v[bi]);
    let c = [
        a[0] + b[0] - p[0],
        a[1] + b[1] - p[1],
        a[2] + b[2] - p[2],
        a[3] + b[3] - p[3],
    ];
    [p, a, b, c]
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::Command;

    /// `spirv-val` (Vulkan 1.1) ; `None` si l'outil est absent.
    pub(crate) fn validate(words: &[u32], name: &str) -> Option<bool> {
        let dir = std::env::temp_dir().join(format!("sb_rectgs_{}_{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gs.spv");
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&bytes)
            .unwrap();
        let out = Command::new("spirv-val")
            .args(["--target-env", "vulkan1.1"])
            .arg(&path)
            .output()
            .ok()?;
        if !out.status.success() {
            eprintln!("{}", String::from_utf8_lossy(&out.stderr));
        }
        Some(out.status.success())
    }

    fn v(location: u32, flat_uint: bool) -> GsVarying {
        GsVarying {
            location,
            flat_uint,
        }
    }

    #[test]
    fn generated_geometry_shaders_validate_for_several_interfaces() {
        let cases: Vec<(&str, Vec<GsVarying>)> = vec![
            ("none", vec![]),
            ("one", vec![v(0, false)]),
            ("three", vec![v(0, false), v(1, false), v(2, false)]),
            ("sparse", vec![v(3, false), v(7, false), v(31, false)]),
            (
                "flat_mix",
                vec![v(0, false), v(1, true), v(4, false), v(5, true)],
            ),
            ("all_flat", vec![v(0, true), v(1, true)]),
        ];
        for (name, varyings) in cases {
            let words = rect_list_geometry_shader(&varyings);
            assert_eq!(words[0], 0x0723_0203);
            match validate(&words, name) {
                Some(ok) => assert!(ok, "spirv-val : {name}"),
                None => eprintln!("spirv-val absent : {name} non validé"),
            }
        }
    }

    fn permutations() -> Vec<[usize; 3]> {
        vec![
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ]
    }

    /// Les 6 ordres des trois coins d'un rectangle plein écran donnent le même rectangle complet.
    #[test]
    fn reference_covers_the_full_rectangle_for_all_six_corner_orders() {
        // coins (0,0), (0,H), (W,H), (W,0) en NDC : on en prend trois (le 4e est à reconstruire)
        let corners = [
            [-1.0, -1.0, 0.5, 1.0],
            [-1.0, 1.0, 0.5, 1.0],
            [1.0, 1.0, 0.5, 1.0],
            [1.0, -1.0, 0.5, 1.0],
        ];
        for triple in [[0, 1, 2], [1, 2, 3], [2, 3, 0], [3, 0, 1]] {
            for perm in permutations() {
                let v = [
                    corners[triple[perm[0]]],
                    corners[triple[perm[1]]],
                    corners[triple[perm[2]]],
                ];
                let out = rect_list_reference(v);
                // les 4 sommets émis sont exactement les 4 coins du rectangle
                for c in corners {
                    assert!(
                        out.iter().any(|o| o == &c),
                        "{triple:?} {perm:?} : coin {c:?} absent de {out:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn reference_degenerate_w_falls_back_to_v0_pivot() {
        let v = [
            [0.0, 0.0, 0.0, 1.0],
            [0.0, 1.0, 0.0, 0.0],
            [1.0, 1.0, 0.0, 1.0],
        ];
        let out = rect_list_reference(v);
        assert_eq!(out[0], v[0]);
        assert_eq!(out[1], v[1]);
    }

    #[test]
    fn generation_is_deterministic_and_declares_geometry_modes() {
        let a = rect_list_geometry_shader(&[v(0, false), v(2, true)]);
        assert_eq!(a, rect_list_geometry_shader(&[v(0, false), v(2, true)]));
        // OpCapability Geometry (2), OpEntryPoint Geometry (3), OutputVertices 4
        let mut caps = Vec::new();
        let mut p = 5;
        let (mut entry_model, mut verts) = (None, None);
        while p < a.len() {
            let (op, n) = ((a[p] & 0xFFFF) as u16, (a[p] >> 16) as usize);
            match op {
                17 => caps.push(a[p + 1]),
                15 => entry_model = Some(a[p + 1]),
                16 if a[p + 2] == 26 => verts = Some(a[p + 3]),
                _ => {}
            }
            p += n;
        }
        assert!(caps.contains(&2));
        assert_eq!(entry_model, Some(3));
        assert_eq!(verts, Some(4));
        // 4 OpEmitVertex et 1 OpEndPrimitive
        let mut emits = 0;
        let mut ends = 0;
        let mut p = 5;
        while p < a.len() {
            match (a[p] & 0xFFFF) as u16 {
                218 => emits += 1,
                219 => ends += 1,
                _ => {}
            }
            p += (a[p] >> 16) as usize;
        }
        assert_eq!((emits, ends), (4, 1));
    }
}
