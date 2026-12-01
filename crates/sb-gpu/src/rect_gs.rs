//! Émulation de la primitive **RECT_LIST** de console AMD (« rectangle list ») : un shader de
//! géométrie SPIR-V généré dynamiquement pour l'interface exacte des sorties du VS.
//!
//! Définition (AMD `DI_PT_RECTLIST`, utilisée par exemple par les passes de blit de RADV/radeonsi avec
//! les trois sommets `(-1,-1)`, `(-1,1)`, `(1,-1)`) : chaque triplet `(v0, v1, v2)` de sommets décrit
//! trois coins d'un rectangle, `v0` étant le coin pivot (adjacent à `v1` et `v2`) ; le quatrième
//! coin est `v3 = v1 + v2 - v0`. Le GS lit un triangle (`triangles`) et émet un `triangle_strip`
//! de 4 sommets `v0, v1, v2, v3` (soit les triangles `(v0, v1, v2)` et `(v1, v2, v3)`) pour **toutes**
//! les sorties du VS : `Position` (vec4) et chaque varying. Les varyings entiers / `flat` ne
//! s'extrapolent pas : la valeur de `v0` est copiée sur les quatre sommets.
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
    // sommets de position
    let p: Vec<u32> = (0..3)
        .map(|i| load(&mut s, ptr_in_f4, f4, pos_in, i))
        .collect();
    let corner = |s: &mut Spv, v: &[u32]| {
        let sum = s.emit(OP_FADD, f4, &[v[1], v[2]]);
        s.emit(OP_FSUB, f4, &[sum, v[0]])
    };
    let p3 = corner(&mut s, &p);
    // varyings : [v0, v1, v2, v3] par varying
    let mut vals: Vec<[u32; 4]> = Vec::new();
    for &(vin, _, flat) in &vars {
        if flat {
            let v: Vec<u32> = (0..3)
                .map(|i| load(&mut s, ptr_in_u4, u4, vin, i))
                .collect();
            vals.push([v[0]; 4]);
        } else {
            let v: Vec<u32> = (0..3)
                .map(|i| load(&mut s, ptr_in_f4, f4, vin, i))
                .collect();
            let v3 = corner(&mut s, &v);
            vals.push([v[0], v[1], v[2], v3]);
        }
    }
    let corners = [p[0], p[1], p[2], p3];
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
