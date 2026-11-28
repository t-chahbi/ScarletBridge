//! Traduction de l'ALU scalaire (SOP*) et vectorielle 32 bits (VOP*) vers SPIR-V.

use super::inst::{Encoding, Instruction, Operand, Src, WaveSize};
use super::translate::{Stage, TResult, Tr, TranslateError, unsupported};
use crate::dxbc_to_spirv::spv::{Sc, Val};

// Opcodes SPIR-V utilisés (spec §3.32).
const OP_IADD: u16 = 128;
const OP_FADD: u16 = 129;
const OP_ISUB: u16 = 130;
const OP_FSUB: u16 = 131;
const OP_IMUL: u16 = 132;
const OP_FMUL: u16 = 133;
const OP_FDIV: u16 = 136;
const OP_IEQ: u16 = 170;
const OP_INE: u16 = 171;
const OP_UGT: u16 = 172;
const OP_SGT: u16 = 173;
const OP_UGE: u16 = 174;
const OP_SGE: u16 = 175;
const OP_ULT: u16 = 176;
const OP_SLT: u16 = 177;
const OP_ULE: u16 = 178;
const OP_SLE: u16 = 179;
const OP_OR: u16 = 197;
const OP_XOR: u16 = 198;
const OP_AND: u16 = 199;
const OP_NOT: u16 = 200;
const OP_SHR: u16 = 194;
const OP_SAR: u16 = 195;
const OP_SHL: u16 = 196;
const OP_BFSEXT: u16 = 202;
const OP_BFUEXT: u16 = 203;
const OP_BITREV: u16 = 204;
const OP_BITCNT: u16 = 205;
const OP_CVT_F2U: u16 = 109;
const OP_CVT_F2S: u16 = 110;
const OP_CVT_S2F: u16 = 111;
const OP_CVT_U2F: u16 = 112;

// Instructions GLSL.std.450.
const G_RNDNE: u32 = 2;
const G_TRUNC: u32 = 3;
const G_SABS: u32 = 5;
const G_FLOOR: u32 = 8;
const G_CEIL: u32 = 9;
const G_FRACT: u32 = 10;
const G_SIN: u32 = 13;
const G_COS: u32 = 14;
const G_EXP2: u32 = 29;
const G_LOG2: u32 = 30;
const G_SQRT: u32 = 31;
const G_RSQRT: u32 = 32;
const G_FMIN: u32 = 37;
const G_UMIN: u32 = 38;
const G_SMIN: u32 = 39;
const G_FMAX: u32 = 40;
const G_UMAX: u32 = 41;
const G_SMAX: u32 = 42;
const G_FCLAMP: u32 = 43;
const G_FMA: u32 = 50;
const G_LDEXP: u32 = 53;
const G_PACK_HALF: u32 = 58;
const G_UNPACK_HALF: u32 = 62;
const G_FIND_ILSB: u32 = 73;
const G_FIND_UMSB: u32 = 75;

impl Tr<'_> {
    /// Point d'entrée : traduit une instruction décodée.
    pub(crate) fn translate_inst(&mut self, i: &Instruction) -> TResult<()> {
        self.cur_name = i.name;
        match i.encoding {
            Encoding::Sop1 | Encoding::Sop2 | Encoding::Sopk | Encoding::Sopc => self.salu(i),
            Encoding::Sopp => self.sopp(i),
            Encoding::Vop1 | Encoding::Vop2 | Encoding::Vopc | Encoding::Vop3 => self.valu(i),
            Encoding::Vop3p => self.vop3p(i),
            Encoding::Smem => self.smem(i),
            Encoding::Mubuf | Encoding::Mtbuf => self.vbuf(i),
            Encoding::Mimg => self.mimg(i),
            Encoding::Exp => self.export(i),
            Encoding::Vintrp => self.vintrp(i),
            Encoding::Ds => self.ds(i),
            Encoding::Flat | Encoding::Global | Encoding::Scratch => self.flat(i),
        }
    }

    // ------------------------------------------------------------ SOPP
    fn sopp(&mut self, i: &Instruction) -> TResult<()> {
        match i.name {
            "s_nop" | "s_waitcnt" | "s_sleep" | "s_setprio" | "s_inst_prefetch" | "s_clause"
            | "s_icache_inv" | "s_denorm_mode" | "s_round_mode" | "s_ttracedata" | "s_code_end"
            | "s_wakeup" | "s_waitcnt_depctr" => Ok(()),
            "s_barrier" if self.cfg.stage == Stage::Compute => {
                // OpControlBarrier Workgroup Workgroup AcquireRelease|WorkgroupMemory
                let (scope, sem) = (self.spv.c_u32(2), self.spv.c_u32(0x108));
                self.spv.emit_void(224, &[scope, scope, sem]);
                Ok(())
            }
            _ => unsupported(i),
        }
    }

    // ------------------------------------------------------------ SALU
    fn s_logic(&mut self, name: &str, a: Val, b: Val) -> Option<Val> {
        let r = match name {
            "and" => self.op2(OP_AND, Sc::U32, a, b),
            "or" => self.op2(OP_OR, Sc::U32, a, b),
            "xor" => self.op2(OP_XOR, Sc::U32, a, b),
            "andn2" => {
                let nb = self.op1(OP_NOT, Sc::U32, b);
                self.op2(OP_AND, Sc::U32, a, nb)
            }
            "orn2" => {
                let nb = self.op1(OP_NOT, Sc::U32, b);
                self.op2(OP_OR, Sc::U32, a, nb)
            }
            "nand" => {
                let t = self.op2(OP_AND, Sc::U32, a, b);
                self.op1(OP_NOT, Sc::U32, t)
            }
            "nor" => {
                let t = self.op2(OP_OR, Sc::U32, a, b);
                self.op1(OP_NOT, Sc::U32, t)
            }
            "xnor" => {
                let t = self.op2(OP_XOR, Sc::U32, a, b);
                self.op1(OP_NOT, Sc::U32, t)
            }
            _ => return None,
        };
        Some(r)
    }

    pub(crate) fn cmp_op(signed: bool, rel: &str) -> Option<u16> {
        Some(match (rel, signed) {
            ("eq", _) => OP_IEQ,
            ("lg", _) | ("ne", _) => OP_INE,
            ("gt", true) => OP_SGT,
            ("gt", false) => OP_UGT,
            ("ge", true) => OP_SGE,
            ("ge", false) => OP_UGE,
            ("lt", true) => OP_SLT,
            ("lt", false) => OP_ULT,
            ("le", true) => OP_SLE,
            ("le", false) => OP_ULE,
            _ => return None,
        })
    }

    fn scc_nonzero(&mut self, r: Val) {
        let b = self.ne0(r);
        self.scc_set(b);
    }

    fn salu(&mut self, i: &Instruction) -> TResult<()> {
        let name = i.base_name();
        let dst = i.dst().copied();
        let srcs: Vec<Operand> = i.srcs().to_vec();
        let nsrc = srcs.len();
        let w64 = name.ends_with("_b64") || name.ends_with("_u64") || name.ends_with("_i64");
        // --- SOPK : registre + simm16
        if i.encoding == Encoding::Sopk {
            return self.salu_sopk(i);
        }
        // --- SOPC
        if i.encoding == Encoding::Sopc {
            let (a, b) = (&srcs[0], &srcs[1]);
            if let Some(rest) = name.strip_prefix("s_cmp_") {
                let (rel, ty) = rest
                    .split_once('_')
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                if ty == "u64" {
                    let ((al, ah), (bl, bh)) = (self.src_pair(a)?, self.src_pair(b)?);
                    let (el, eh) = (
                        self.op2(OP_IEQ, Sc::Bool, al, bl),
                        self.op2(OP_IEQ, Sc::Bool, ah, bh),
                    );
                    let eq = self.bool_and(el, eh);
                    let r = if rel == "lg" { self.bool_not(eq) } else { eq };
                    self.scc_set(r);
                    return Ok(());
                }
                let op = Self::cmp_op(ty == "i32", rel)
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                let (av, bv) = (self.src_u32(a)?, self.src_u32(b)?);
                let (av, bv) = if ty == "i32" {
                    (self.spv.bitcast(av, Sc::I32), self.spv.bitcast(bv, Sc::I32))
                } else {
                    (av, bv)
                };
                let r = self.op2(op, Sc::Bool, av, bv);
                self.scc_set(r);
                return Ok(());
            }
            if name == "s_bitcmp0_b32" || name == "s_bitcmp1_b32" {
                let (av, bv) = (self.src_u32(a)?, self.src_u32(b)?);
                let m31 = self.cu(31);
                let sh = self.op2(OP_AND, Sc::U32, bv, m31);
                let t = self.op2(OP_SHR, Sc::U32, av, sh);
                let one = self.cu(1);
                let bit = self.op2(OP_AND, Sc::U32, t, one);
                let nz = self.ne0(bit);
                let r = if name == "s_bitcmp0_b32" {
                    self.bool_not(nz)
                } else {
                    nz
                };
                self.scc_set(r);
                return Ok(());
            }
            return unsupported(i);
        }
        let Some(dst) = dst else {
            return unsupported(i);
        };

        // --- saveexec : sdst = exec ; exec = f(src, exec)
        if let Some(base) = name.strip_prefix("s_").and_then(|n| {
            n.strip_suffix("_saveexec_b64")
                .or_else(|| n.strip_suffix("_saveexec_b32"))
        }) {
            let is64 = name.ends_with("_b64");
            // En wave32, LLVM émet parfois la variante _b64 (EXEC fait 64 bits
            // architecturalement) : la moitié haute est sans effet sur les lanes.
            if !is64 && self.wave == WaveSize::W64 {
                return Err(TranslateError::Unsupported(format!(
                    "{name} dans une vague {:?}",
                    self.wave
                )));
            }
            let (el, eh) = (
                self.sload(126),
                if is64 { self.sload(127) } else { self.cu(0) },
            );
            let (sl, sh) = if is64 {
                self.src_pair(&srcs[0])?
            } else {
                (self.src_u32(&srcs[0])?, self.cu(0))
            };
            let (nl, nh) = (self.s_logic(base, sl, el), self.s_logic(base, sh, eh));
            let (Some(nl), Some(nh)) = (nl, nh) else {
                return unsupported(i);
            };
            if is64 {
                self.write_s_pair(&dst, el, eh)?;
            } else {
                self.write_s(&dst, el)?;
            }
            let (a, b) = (self.svar(126), self.svar(127));
            self.store_u32(a, nl);
            if is64 {
                self.store_u32(b, nh);
                let any = self.op2(OP_OR, Sc::U32, nl, nh);
                self.scc_nonzero(any);
            } else {
                self.scc_nonzero(nl);
            }
            return Ok(());
        }

        // --- wrexec : sdst = exec = f(src0, src1) (ou f(src0, exec) si 1 opérande)
        if let Some(base) = name.strip_prefix("s_").and_then(|n| {
            n.strip_suffix("_wrexec_b64")
                .or_else(|| n.strip_suffix("_wrexec_b32"))
        }) {
            let is64 = name.ends_with("_b64");
            // En wave32, LLVM émet parfois la variante _b64 (EXEC fait 64 bits
            // architecturalement) : la moitié haute est sans effet sur les lanes.
            if !is64 && self.wave == WaveSize::W64 {
                return Err(TranslateError::Unsupported(format!(
                    "{name} dans une vague {:?}",
                    self.wave
                )));
            }
            let (al, ah) = if is64 {
                self.src_pair(&srcs[0])?
            } else {
                (self.src_u32(&srcs[0])?, self.cu(0))
            };
            let (bl, bh) = if srcs.len() >= 2 {
                if is64 {
                    self.src_pair(&srcs[1])?
                } else {
                    (self.src_u32(&srcs[1])?, self.cu(0))
                }
            } else {
                (
                    self.sload(126),
                    if is64 { self.sload(127) } else { self.cu(0) },
                )
            };
            let (nl, nh) = (self.s_logic(base, al, bl), self.s_logic(base, ah, bh));
            let (Some(nl), Some(nh)) = (nl, nh) else {
                return unsupported(i);
            };
            if is64 {
                self.write_s_pair(&dst, nl, nh)?;
            } else {
                self.write_s(&dst, nl)?;
            }
            let (a, b) = (self.svar(126), self.svar(127));
            self.store_u32(a, nl);
            if is64 {
                self.store_u32(b, nh);
                let any = self.op2(OP_OR, Sc::U32, nl, nh);
                self.scc_nonzero(any);
            } else {
                self.scc_nonzero(nl);
            }
            return Ok(());
        }

        // --- s_bitreplicate_b64_b32 : D[2i+1] = D[2i] = src[i] (SCC inchangé)
        if name == "s_bitreplicate_b64_b32" {
            let a = self.src_u32(&srcs[0])?;
            let c16 = self.cu(16);
            let mask16 = self.cu(0xFFFF);
            let lo_bits = self.op2(OP_AND, Sc::U32, a, mask16);
            let hi_bits = self.op2(OP_SHR, Sc::U32, a, c16);
            let lo = self.bit_spread16(lo_bits);
            let hi = self.bit_spread16(hi_bits);
            return self.write_s_pair(&dst, lo, hi);
        }

        // --- s_bfm_b64 : masque de (a+1) bits décalé de b (a, b dans [0,63])
        if name == "s_bfm_b64" {
            if srcs.len() < 2 {
                return unsupported(i);
            }
            let (a, b) = (self.src_u32(&srcs[0])?, self.src_u32(&srcs[1])?);
            let (lo, hi) = self.bfm64(a, b);
            self.write_s_pair(&dst, lo, hi)?;
            let any = self.op2(OP_OR, Sc::U32, lo, hi);
            self.scc_nonzero(any);
            return Ok(());
        }

        // --- 64 bits (composante par composante)
        if w64 {
            return self.salu64(i, name, &dst, &srcs);
        }

        // --- 32 bits
        let a = if nsrc >= 1 {
            Some(self.src_u32(&srcs[0])?)
        } else {
            None
        };
        let b = if nsrc >= 2 {
            Some(self.src_u32(&srcs[1])?)
        } else {
            None
        };
        let base = name.strip_suffix("_b32").unwrap_or(name);
        let logic = base.strip_prefix("s_").and_then(|n| match (a, b) {
            (Some(a), Some(b)) => self.s_logic(n, a, b),
            _ => None,
        });
        if let Some(r) = logic {
            self.scc_nonzero(r);
            return self.write_s(&dst, r);
        }
        let r = match (name, a, b) {
            ("s_mov_b32", Some(a), _) => a,
            ("s_cmov_b32", Some(a), _) => {
                let old = self.src_u32(&dst)?;
                let c = self.scc_get();
                self.select(c, a, old)
            }
            ("s_cselect_b32", Some(a), Some(b)) => {
                let c = self.scc_get();
                self.select(c, a, b)
            }
            ("s_not_b32", Some(a), _) => {
                let r = self.op1(OP_NOT, Sc::U32, a);
                self.scc_nonzero(r);
                r
            }
            ("s_brev_b32", Some(a), _) => self.op1(OP_BITREV, Sc::U32, a),
            ("s_bcnt1_i32_b32", Some(a), _) => {
                let r = self.op1(OP_BITCNT, Sc::U32, a);
                self.scc_nonzero(r);
                r
            }
            ("s_ff1_i32_b32", Some(a), _) => {
                let r = self.glsl(Sc::I32, G_FIND_ILSB, &[a]);
                self.spv.bitcast(r, Sc::U32)
            }
            ("s_flbit_i32_b32", Some(a), _) => {
                let msb = self.glsl(Sc::I32, G_FIND_UMSB, &[a]);
                let msb = self.spv.bitcast(msb, Sc::U32);
                let c31 = self.cu(31);
                let lz = self.op2(OP_ISUB, Sc::U32, c31, msb);
                let zero = self.cu(0);
                let is0 = self.op2(OP_IEQ, Sc::Bool, a, zero);
                let m1 = self.cu(u32::MAX);
                self.select(is0, m1, lz)
            }
            ("s_abs_i32", Some(a), _) => {
                let ai = self.spv.bitcast(a, Sc::I32);
                let r = self.glsl(Sc::I32, G_SABS, &[ai]);
                let r = self.spv.bitcast(r, Sc::U32);
                self.scc_nonzero(r);
                r
            }
            ("s_sext_i32_i8", Some(a), _) | ("s_sext_i32_i16", Some(a), _) => {
                let w = if name.ends_with("i8") { 8 } else { 16 };
                let (z, c) = (self.cu(0), self.cu(w));
                let ai = self.spv.bitcast(a, Sc::I32);
                let r = self.spv.val(OP_BFSEXT, Sc::I32, 1, &[ai.id, z.id, c.id]);
                self.spv.bitcast(r, Sc::U32)
            }
            ("s_add_u32", Some(a), Some(b)) => {
                let r = self.op2(OP_IADD, Sc::U32, a, b);
                let c = self.op2(OP_ULT, Sc::Bool, r, a);
                self.scc_set(c);
                r
            }
            ("s_sub_u32", Some(a), Some(b)) => {
                let r = self.op2(OP_ISUB, Sc::U32, a, b);
                let c = self.op2(OP_ULT, Sc::Bool, a, b);
                self.scc_set(c);
                r
            }
            ("s_add_i32", Some(a), Some(b)) | ("s_sub_i32", Some(a), Some(b)) => {
                let add = name == "s_add_i32";
                let r = self.op2(if add { OP_IADD } else { OP_ISUB }, Sc::U32, a, b);
                let (x, y) = (
                    self.op2(OP_XOR, Sc::U32, a, b),
                    self.op2(OP_XOR, Sc::U32, a, r),
                );
                let ov = if add {
                    let nx = self.op1(OP_NOT, Sc::U32, x);
                    self.op2(OP_AND, Sc::U32, nx, y)
                } else {
                    self.op2(OP_AND, Sc::U32, x, y)
                };
                let c31 = self.cu(31);
                let top = self.op2(OP_SHR, Sc::U32, ov, c31);
                self.scc_nonzero(top);
                r
            }
            ("s_addc_u32", Some(a), Some(b)) | ("s_subb_u32", Some(a), Some(b)) => {
                let add = name == "s_addc_u32";
                let cin = {
                    let c = self.scc_get();
                    let (one, zero) = (self.cu(1), self.cu(0));
                    self.select(c, one, zero)
                };
                let t = self.op2(if add { OP_IADD } else { OP_ISUB }, Sc::U32, a, b);
                let r = self.op2(if add { OP_IADD } else { OP_ISUB }, Sc::U32, t, cin);
                let (c1, c2) = if add {
                    (
                        self.op2(OP_ULT, Sc::Bool, t, a),
                        self.op2(OP_ULT, Sc::Bool, r, t),
                    )
                } else {
                    (
                        self.op2(OP_ULT, Sc::Bool, a, b),
                        self.op2(OP_ULT, Sc::Bool, t, cin),
                    )
                };
                let c = self.bool_or(c1, c2);
                self.scc_set(c);
                r
            }
            ("s_min_u32" | "s_max_u32" | "s_min_i32" | "s_max_i32", Some(a), Some(b)) => {
                let signed = name.ends_with("i32");
                let is_min = name.contains("min");
                let (x, y) = if signed {
                    (self.spv.bitcast(a, Sc::I32), self.spv.bitcast(b, Sc::I32))
                } else {
                    (a, b)
                };
                let cmp = Self::cmp_op(signed, if is_min { "lt" } else { "gt" }).unwrap_or(OP_ULT);
                let pick_a = self.op2(cmp, Sc::Bool, x, y);
                self.scc_set(pick_a);
                self.select(pick_a, a, b)
            }
            ("s_lshl_b32" | "s_lshr_b32" | "s_ashr_i32", Some(a), Some(b)) => {
                let m31 = self.cu(31);
                let sh = self.op2(OP_AND, Sc::U32, b, m31);
                let op = match name {
                    "s_lshl_b32" => OP_SHL,
                    "s_lshr_b32" => OP_SHR,
                    _ => OP_SAR,
                };
                let r = if op == OP_SAR {
                    let ai = self.spv.bitcast(a, Sc::I32);
                    let r = self.spv.val(OP_SAR, Sc::I32, 1, &[ai.id, sh.id]);
                    self.spv.bitcast(r, Sc::U32)
                } else {
                    self.op2(op, Sc::U32, a, sh)
                };
                self.scc_nonzero(r);
                r
            }
            ("s_mul_i32", Some(a), Some(b)) => self.op2(OP_IMUL, Sc::U32, a, b),
            ("s_mul_hi_u32", Some(a), Some(b)) => self.mul_hi(a, b, false),
            ("s_mul_hi_i32", Some(a), Some(b)) => self.mul_hi(a, b, true),
            ("s_bfe_u32" | "s_bfe_i32", Some(a), Some(b)) => {
                let signed = name == "s_bfe_i32";
                let r = self.bfe(a, b, signed);
                self.scc_nonzero(r);
                r
            }
            ("s_bfm_b32", Some(a), Some(b)) => {
                let m31 = self.cu(31);
                let (w, o) = (
                    self.op2(OP_AND, Sc::U32, a, m31),
                    self.op2(OP_AND, Sc::U32, b, m31),
                );
                let one = self.cu(1);
                let sh = self.op2(OP_SHL, Sc::U32, one, w);
                let mask = self.op2(OP_ISUB, Sc::U32, sh, one);
                self.op2(OP_SHL, Sc::U32, mask, o)
            }
            ("s_absdiff_i32", Some(a), Some(b)) => {
                let (x, y) = (self.spv.bitcast(a, Sc::I32), self.spv.bitcast(b, Sc::I32));
                let d = self.spv.val(OP_ISUB, Sc::I32, 1, &[x.id, y.id]);
                let r = self.glsl(Sc::I32, G_SABS, &[d]);
                let r = self.spv.bitcast(r, Sc::U32);
                self.scc_nonzero(r);
                r
            }
            ("s_pack_ll_b32_b16" | "s_pack_lh_b32_b16" | "s_pack_hh_b32_b16", Some(a), Some(b)) => {
                let (lo_mask, hi_mask, c16) = (self.cu(0xFFFF), self.cu(0xFFFF_0000), self.cu(16));
                let lo = if name == "s_pack_hh_b32_b16" {
                    self.op2(OP_SHR, Sc::U32, a, c16)
                } else {
                    self.op2(OP_AND, Sc::U32, a, lo_mask)
                };
                let hi = if name == "s_pack_ll_b32_b16" {
                    self.op2(OP_SHL, Sc::U32, b, c16)
                } else {
                    self.op2(OP_AND, Sc::U32, b, hi_mask)
                };
                self.op2(OP_OR, Sc::U32, lo, hi)
            }
            ("s_getpc_b64", _, _) => return unsupported(i),
            _ => return self.salu_ext32(i, name, &dst, &srcs),
        };
        let new_alias = match (name, dst.src) {
            ("s_mov_b32", Src::Sgpr(d)) => match srcs.first().map(|o| o.src) {
                Some(Src::Sgpr(s)) => Some((d, self.sgpr_alias.get(&s).copied().unwrap_or((s, 0)))),
                _ => None,
            },
            ("s_add_u32" | "s_add_i32", Src::Sgpr(d)) => {
                let imm_of = |s: Src| match s {
                    Src::InlineInt(v) => Some(i64::from(v)),
                    Src::Literal(v) => Some(i64::from(v)),
                    _ => None,
                };
                match (srcs.first().map(|o| o.src), srcs.get(1).map(|o| o.src)) {
                    (Some(Src::Sgpr(s)), Some(other)) | (Some(other), Some(Src::Sgpr(s))) => {
                        imm_of(other).map(|k| {
                            let (orig, off) = self.sgpr_alias.get(&s).copied().unwrap_or((s, 0));
                            (d, (orig, off.saturating_add(k)))
                        })
                    }
                    _ => None,
                }
            }
            ("s_sub_u32" | "s_sub_i32", Src::Sgpr(d)) => {
                // pointeur - constante (la constante est le second opérande)
                match (srcs.first().map(|o| o.src), srcs.get(1).map(|o| o.src)) {
                    (Some(Src::Sgpr(s)), Some(Src::InlineInt(k))) => {
                        let (orig, off) = self.sgpr_alias.get(&s).copied().unwrap_or((s, 0));
                        Some((d, (orig, off.saturating_sub(i64::from(k)))))
                    }
                    (Some(Src::Sgpr(s)), Some(Src::Literal(k))) => {
                        let (orig, off) = self.sgpr_alias.get(&s).copied().unwrap_or((s, 0));
                        Some((d, (orig, off.saturating_sub(i64::from(k)))))
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        let new_const = match (name, dst.src) {
            ("s_mov_b32", Src::Sgpr(d)) => match srcs.first().map(|o| o.src) {
                Some(Src::InlineInt(v)) => Some((d, v as u32)),
                Some(Src::Literal(v)) => Some((d, v)),
                Some(Src::InlineFloat(f)) => Some((d, Src::inline_float_value(f).to_bits())),
                Some(Src::Null) => Some((d, 0)),
                Some(Src::Sgpr(s)) => self.sgpr_const.get(&s).copied().map(|v| (d, v)),
                _ => None,
            },
            _ => None,
        };
        let new_desc = match (name, dst.src) {
            ("s_mov_b32", Src::Sgpr(d)) => match srcs.first().map(|o| o.src) {
                Some(Src::Sgpr(s)) => self.desc_words.get(&s).copied().map(|dw| (d, dw)),
                _ => None,
            },
            _ => None,
        };
        let new_alias_fresh = new_alias.map(|(d, (orig, _))| {
            let src_fresh = srcs
                .first()
                .and_then(|o| match o.src {
                    Src::Sgpr(s) => self.sgpr_alias_fresh_user.get(&s).copied(),
                    _ => None,
                })
                .unwrap_or_else(|| !self.last_writer.contains_key(&orig));
            (d, src_fresh)
        });
        self.write_s(&dst, r)?;
        if let Some((d, target)) = new_alias {
            self.sgpr_alias.insert(d, target);
        }
        if let Some((d, fresh)) = new_alias_fresh {
            self.sgpr_alias_fresh_user.insert(d, fresh);
        }
        if let Some((d, val)) = new_const {
            self.sgpr_const.insert(d, val);
        }
        if let Some((d, dw)) = new_desc {
            self.desc_words.insert(d, dw);
        }
        Ok(())
    }

    /// `s_bfe_*` : `src1[4:0]` = offset, `src1[22:16]` = largeur.
    fn bfe(&mut self, a: Val, b: Val, signed: bool) -> Val {
        let (m31, c16, m7f, c32) = (self.cu(31), self.cu(16), self.cu(0x7F), self.cu(32));
        let off = self.op2(OP_AND, Sc::U32, b, m31);
        let w = {
            let t = self.op2(OP_SHR, Sc::U32, b, c16);
            self.op2(OP_AND, Sc::U32, t, m7f)
        };
        let room = self.op2(OP_ISUB, Sc::U32, c32, off);
        let w = self.glsl(Sc::U32, G_UMIN, &[w, room]);
        if signed {
            let ai = self.spv.bitcast(a, Sc::I32);
            let r = self.spv.val(OP_BFSEXT, Sc::I32, 1, &[ai.id, off.id, w.id]);
            self.spv.bitcast(r, Sc::U32)
        } else {
            self.spv.val(OP_BFUEXT, Sc::U32, 1, &[a.id, off.id, w.id])
        }
    }

    pub(crate) fn mul_hi(&mut self, a: Val, b: Val, signed: bool) -> Val {
        let u = self.spv.ty(Sc::U32, 1);
        let st = self.spv.structure(&[u, u]);
        let (x, y) = if signed {
            let (x, y) = (self.spv.bitcast(a, Sc::I32), self.spv.bitcast(b, Sc::I32));
            let i = self.spv.ty(Sc::I32, 1);
            let st_i = self.spv.structure(&[i, i]);
            let r = self.spv.emit(152, st_i, &[x.id, y.id]);
            let hi = self.spv.val(81, Sc::I32, 1, &[r, 1]);
            return self.spv.bitcast(hi, Sc::U32);
        } else {
            (a, b)
        };
        let r = self.spv.emit(151, st, &[x.id, y.id]);
        self.spv.val(81, Sc::U32, 1, &[r, 1])
    }

    fn salu_sopk(&mut self, i: &Instruction) -> TResult<()> {
        let name = i.name;
        let imm = i.mods.imm as u32 & 0xFFFF;
        let sext = ((imm << 16) as i32 >> 16) as u32;
        if matches!(
            name,
            "s_waitcnt_vscnt"
                | "s_waitcnt_vmcnt"
                | "s_waitcnt_expcnt"
                | "s_waitcnt_lgkmcnt"
                | "s_version"
        ) {
            return Ok(());
        }
        if let Some(rest) = name.strip_prefix("s_cmpk_") {
            let (rel, ty) = rest
                .split_once('_')
                .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
            let signed = ty == "i32";
            let op = Self::cmp_op(signed, rel)
                .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
            let a = self.src_u32(&i.operands[0])?;
            let k = self.cu(if signed { sext } else { imm });
            let (a, k) = if signed {
                (self.spv.bitcast(a, Sc::I32), self.spv.bitcast(k, Sc::I32))
            } else {
                (a, k)
            };
            let r = self.op2(op, Sc::Bool, a, k);
            self.scc_set(r);
            return Ok(());
        }
        let dst = i.operands[0];
        let r = match name {
            "s_movk_i32" => self.cu(sext),
            "s_cmovk_i32" => {
                let old = self.src_u32(&dst)?;
                let k = self.cu(sext);
                let c = self.scc_get();
                self.select(c, k, old)
            }
            "s_addk_i32" => {
                let a = self.src_u32(&dst)?;
                let k = self.cu(sext);
                let r = self.op2(OP_IADD, Sc::U32, a, k);
                let (x, y) = (
                    self.op2(OP_XOR, Sc::U32, a, k),
                    self.op2(OP_XOR, Sc::U32, a, r),
                );
                let nx = self.op1(OP_NOT, Sc::U32, x);
                let ov = self.op2(OP_AND, Sc::U32, nx, y);
                let c31 = self.cu(31);
                let top = self.op2(OP_SHR, Sc::U32, ov, c31);
                self.scc_nonzero(top);
                r
            }
            "s_mulk_i32" => {
                let a = self.src_u32(&dst)?;
                let k = self.cu(sext);
                self.op2(OP_IMUL, Sc::U32, a, k)
            }
            _ => return unsupported(i),
        };
        let addk_alias = if name == "s_addk_i32"
            && let Src::Sgpr(d) = dst.src
        {
            let (orig, off) = self.sgpr_alias.get(&d).copied().unwrap_or((d, 0));
            Some((d, (orig, off.saturating_add(i64::from(sext as i32)))))
        } else {
            None
        };
        self.write_s(&dst, r)?;
        if name == "s_movk_i32"
            && let Src::Sgpr(d) = dst.src
        {
            self.sgpr_const.insert(d, sext);
        }
        if let Some((d, target)) = addk_alias {
            self.sgpr_alias.insert(d, target);
        }
        Ok(())
    }

    /// Étale les 16 bits bas de `x` sur les bits pairs d'un dword (les bits
    /// impairs valent 0) : `3 << (2*i)` pour chaque bit i de `x`.
    fn bit_spread16(&mut self, x: Val) -> Val {
        let step = |t: &mut Self, v: Val, shift: u32, mask: u32| {
            let c = t.cu(shift);
            let m = t.cu(mask);
            let s = t.op2(OP_SHL, Sc::U32, v, c);
            let o = t.op2(OP_OR, Sc::U32, v, s);
            t.op2(OP_AND, Sc::U32, o, m)
        };
        let x = step(self, x, 8, 0x00FF_00FF);
        let x = step(self, x, 4, 0x0F0F_0F0F);
        let x = step(self, x, 2, 0x3333_3333);
        step(self, x, 1, 0x5555_5555)
    }

    /// `s_bfm_b64` : `(1 << (a+1)) - 1` décalé de `b`, en 32 bits par moitié.
    /// `a` et `b` sont réduits à 6 bits. Le cas `a = 63` donne un masque plein
    /// (évite un décalage de 64, indéfini en SPIR-V).
    fn bfm64(&mut self, a: Val, b: Val) -> (Val, Val) {
        let c31 = self.cu(31);
        let c32 = self.cu(32);
        let c63 = self.cu(63);
        let all = self.cu(u32::MAX);
        let zero = self.cu(0);
        let w = self.op2(OP_AND, Sc::U32, a, c63);
        let sh = self.op2(OP_AND, Sc::U32, b, c63);

        // moitié basse : bits [0, min(w,31)] à 1
        let wl = {
            let lt = self.op2(OP_ULT, Sc::Bool, w, c32);
            self.select(lt, w, c31)
        };
        let shl = self.op2(OP_ISUB, Sc::U32, c31, wl);
        let lo_mask = self.op2(OP_SHR, Sc::U32, all, shl);

        // moitié haute : w >= 32 seulement, largeur w-31
        let wh = self.op2(OP_ISUB, Sc::U32, c63, w);
        let wh = {
            let lt = self.op2(OP_ULT, Sc::Bool, wh, c32);
            self.select(lt, wh, c31)
        };
        let hi_full = self.op2(OP_SHR, Sc::U32, all, wh);
        let hi_mask = {
            let ge = self.op2(OP_UGE, Sc::Bool, w, c32);
            self.select(ge, hi_full, zero)
        };

        // décalage 64 bits par sh, composante par composante
        let lt32 = self.op2(OP_ULT, Sc::Bool, sh, c32);
        let s = self.op2(OP_AND, Sc::U32, sh, c31);
        let lo_sh = self.op2(OP_SHL, Sc::U32, lo_mask, s);
        let hi_sh = self.op2(OP_SHL, Sc::U32, hi_mask, s);
        let inv = self.op2(OP_ISUB, Sc::U32, c32, s);
        let inv = self.op2(OP_AND, Sc::U32, inv, c31);
        let carry = self.op2(OP_SHR, Sc::U32, lo_mask, inv);
        let carry = {
            // sh % 32 == 0 : pas de report
            let is0 = self.op2(OP_IEQ, Sc::Bool, s, zero);
            self.select(is0, zero, carry)
        };
        let hi_lt32 = self.op2(OP_OR, Sc::U32, hi_sh, carry);
        let hi_ge32 = self.op2(OP_SHL, Sc::U32, lo_mask, s);
        let lo = self.select(lt32, lo_sh, zero);
        let hi = self.select(lt32, hi_lt32, hi_ge32);
        (lo, hi)
    }

    /// Opérations 64 bits scalaires de type masque/logique (composante par composante).
    fn salu64(
        &mut self,
        i: &Instruction,
        name: &str,
        dst: &Operand,
        srcs: &[Operand],
    ) -> TResult<()> {
        if matches!(
            name,
            "s_lshl_b64"
                | "s_lshr_b64"
                | "s_ashr_i64"
                | "s_wqm_b64"
                | "s_brev_b64"
                | "s_bcnt0_i32_b64"
                | "s_ff1_i32_b64"
                | "s_flbit_i32_b64"
                | "s_bitset0_b64"
                | "s_bitset1_b64"
        ) {
            return self.salu64_ext(i, name, dst, srcs);
        }
        let base = name.strip_suffix("_b64").unwrap_or(name);
        let (lo, hi) = match (base, srcs.len()) {
            ("s_mov", 1) => self.src_pair(&srcs[0])?,
            ("s_not", 1) => {
                let (a, b) = self.src_pair(&srcs[0])?;
                let (l, h) = (self.op1(OP_NOT, Sc::U32, a), self.op1(OP_NOT, Sc::U32, b));
                let any = self.op2(OP_OR, Sc::U32, l, h);
                self.scc_nonzero(any);
                (l, h)
            }
            ("s_cselect" | "s_cmov", n) if n >= 1 => {
                let (a, b) = if n == 2 {
                    (srcs[0], srcs[1])
                } else {
                    (srcs[0], *dst)
                };
                let ((al, ah), (bl, bh)) = (self.src_pair(&a)?, self.src_pair(&b)?);
                let c = self.scc_get();
                (self.select(c, al, bl), self.select(c, ah, bh))
            }
            ("s_bcnt1_i32", 1) => {
                let (a, b) = self.src_pair(&srcs[0])?;
                let (ca, cb) = (
                    self.op1(OP_BITCNT, Sc::U32, a),
                    self.op1(OP_BITCNT, Sc::U32, b),
                );
                let r = self.op2(OP_IADD, Sc::U32, ca, cb);
                self.scc_nonzero(r);
                return self.write_s(dst, r);
            }
            (n, 2) if n.starts_with("s_") && !n.starts_with("s_cmp") => {
                let ((al, ah), (bl, bh)) = (self.src_pair(&srcs[0])?, self.src_pair(&srcs[1])?);
                let key = &n[2..];
                let (Some(l), Some(h)) = (self.s_logic(key, al, bl), self.s_logic(key, ah, bh))
                else {
                    return unsupported(i);
                };
                let any = self.op2(OP_OR, Sc::U32, l, h);
                self.scc_nonzero(any);
                (l, h)
            }
            _ => return unsupported(i),
        };
        let mov64_alias = if base == "s_mov"
            && let (Src::Sgpr(d), Some(Src::Sgpr(s))) = (dst.src, srcs.first().map(|o| o.src))
        {
            let orig_lo = self.sgpr_alias.get(&s).copied().unwrap_or((s, 0));
            let orig_hi = self
                .sgpr_alias
                .get(&(s.saturating_add(1)))
                .copied()
                .unwrap_or((s.saturating_add(1), 0));
            Some((d, orig_lo, orig_hi))
        } else {
            None
        };
        let mov64_const = if base == "s_mov"
            && let Src::Sgpr(d) = dst.src
        {
            match srcs.first().map(|o| o.src) {
                Some(Src::InlineInt(v)) => {
                    let v64 = i64::from(v) as u64;
                    Some((d, v64 as u32, (v64 >> 32) as u32))
                }
                Some(Src::Literal(v)) => Some((d, v, 0)),
                Some(Src::InlineFloat(f)) => Some((d, Src::inline_float_value(f).to_bits(), 0)),
                Some(Src::Null) => Some((d, 0, 0)),
                Some(Src::Sgpr(s)) => {
                    match (
                        self.sgpr_const.get(&s).copied(),
                        self.sgpr_const.get(&s.saturating_add(1)).copied(),
                    ) {
                        (Some(cl), Some(ch)) => Some((d, cl, ch)),
                        _ => None,
                    }
                }
                _ => None,
            }
        } else {
            None
        };
        let mov64_desc = if base == "s_mov"
            && let (Src::Sgpr(d), Some(Src::Sgpr(s))) = (dst.src, srcs.first().map(|o| o.src))
        {
            Some((
                d,
                self.desc_words.get(&s).copied(),
                self.desc_words.get(&s.saturating_add(1)).copied(),
            ))
        } else {
            None
        };
        self.write_s_pair(dst, lo, hi)?;
        if let Some((d, orig_lo, orig_hi)) = mov64_alias {
            self.sgpr_alias.insert(d, orig_lo);
            self.sgpr_alias.insert(d.saturating_add(1), orig_hi);
        }
        if let Some((d, cl, ch)) = mov64_const {
            self.sgpr_const.insert(d, cl);
            self.sgpr_const.insert(d.saturating_add(1), ch);
        }
        if let Some((d, d0, d1)) = mov64_desc {
            if let Some(w) = d0 {
                self.desc_words.insert(d, w);
            }
            if let Some(w) = d1 {
                self.desc_words.insert(d.saturating_add(1), w);
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ VALU
    /// Applique `omod`/`clamp` à un résultat flottant puis l'écrit.
    fn finish_f32(&mut self, i: &Instruction, r: Val) -> TResult<()> {
        let mut r = r;
        match i.mods.omod {
            1 => {
                let t = self.cf(2.0);
                r = self.op2(OP_FMUL, Sc::F32, r, t);
            }
            2 => {
                let t = self.cf(4.0);
                r = self.op2(OP_FMUL, Sc::F32, r, t);
            }
            3 => {
                let t = self.cf(0.5);
                r = self.op2(OP_FMUL, Sc::F32, r, t);
            }
            _ => {}
        }
        if i.mods.clamp {
            let (z, o) = (self.cf(0.0), self.cf(1.0));
            r = self.glsl(Sc::F32, G_FCLAMP, &[r, z, o]);
        }
        let dst = *i
            .dst()
            .ok_or_else(|| TranslateError::Unsupported(i.name.into()))?;
        self.write_dst(&dst, r)
    }

    pub(crate) fn fargs(&mut self, i: &Instruction, n: usize) -> TResult<Vec<Val>> {
        let s = i.srcs();
        if s.len() < n {
            return unsupported(i);
        }
        (0..n).map(|k| self.src_f32(&s[k])).collect()
    }

    pub(crate) fn uargs(&mut self, i: &Instruction, n: usize) -> TResult<Vec<Val>> {
        let s = i.srcs();
        if s.len() < n {
            return unsupported(i);
        }
        (0..n).map(|k| self.src_u32(&s[k])).collect()
    }

    /// `v_permlane16_b32` / `v_permlanex16_b32` : chaque lane lit le VGPR d'une
    /// autre lane de son groupe de 16. Les sélecteurs (4 bits par lane) sont dans
    /// les deux sources scalaires : lanes 0..7 dans `src1`, 8..15 dans `src2`.
    /// `cross` inverse le bit 4 (lecture dans l'autre rangée de 16 de la vague).
    fn permlane(&mut self, i: &Instruction, cross: bool) -> TResult<()> {
        let name = i.base_name();
        let srcs = i.srcs();
        if srcs.len() < 3 {
            return unsupported(i);
        }
        let dst = *i
            .dst()
            .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
        let value = self.src_u32(&srcs[0])?;
        let sel_lo = self.src_u32(&srcs[1])?;
        let sel_hi = self.src_u32(&srcs[2])?;

        let lane = self.lane_id();
        let c7 = self.cu(7);
        let c8 = self.cu(8);
        let c15 = self.cu(15);
        let c16 = self.cu(16);
        let idx = self.op2(OP_AND, Sc::U32, lane, c15);
        // mot de sélecteurs : nibbles 0..7 = src1, 8..15 = src2
        let hi_half = self.op2(OP_UGE, Sc::Bool, idx, c8);
        let word = self.select(hi_half, sel_hi, sel_lo);
        let nib = self.op2(OP_AND, Sc::U32, idx, c7);
        let two = self.cu(2);
        let sh = self.op2(OP_SHL, Sc::U32, nib, two);
        let pick = self.op2(OP_SHR, Sc::U32, word, sh);
        let pick = self.op2(OP_AND, Sc::U32, pick, c15);

        // base du groupe : bits 4 (et 5 en wave64), bit 4 inversé pour x16
        let bit4 = self.op2(OP_AND, Sc::U32, lane, c16);
        let row = if self.wave == WaveSize::W64 {
            let c32 = self.cu(32);
            self.op2(OP_AND, Sc::U32, lane, c32)
        } else {
            self.cu(0)
        };
        let group = if cross {
            let flipped = self.op2(OP_XOR, Sc::U32, bit4, c16);
            self.op2(OP_OR, Sc::U32, flipped, row)
        } else {
            self.op2(OP_OR, Sc::U32, bit4, row)
        };
        let src_lane = self.op2(OP_OR, Sc::U32, group, pick);

        self.spv.caps.insert(65); // GroupNonUniformShuffle
        let scope = self.cu(3); // Subgroup
        let r = self
            .spv
            .val(345, Sc::U32, 1, &[scope.id, value.id, src_lane.id]);
        self.write_dst(&dst, r)
    }

    fn ibin(&mut self, i: &Instruction, op: u16) -> TResult<()> {
        let a = self.uargs(i, 2)?;
        let r = self.op2(op, Sc::U32, a[0], a[1]);
        let d = *i
            .dst()
            .ok_or_else(|| TranslateError::Unsupported(i.name.into()))?;
        self.write_dst(&d, r)
    }

    fn fbin(&mut self, i: &Instruction, op: u16) -> TResult<()> {
        let a = self.fargs(i, 2)?;
        let r = self.op2(op, Sc::F32, a[0], a[1]);
        self.finish_f32(i, r)
    }

    fn fun1(&mut self, i: &Instruction, g: u32) -> TResult<()> {
        let a = self.fargs(i, 1)?;
        let r = self.glsl(Sc::F32, g, &[a[0]]);
        self.finish_f32(i, r)
    }

    /// `min`/`max`/`med`-style sur entiers signés/non signés via GLSL.
    fn imin_max(&mut self, i: &Instruction, g: u32, signed: bool) -> TResult<()> {
        let a = self.uargs(i, 2)?;
        let sc = if signed { Sc::I32 } else { Sc::U32 };
        let (x, y) = (self.spv.bitcast(a[0], sc), self.spv.bitcast(a[1], sc));
        let r = self.glsl(sc, g, &[x, y]);
        let d = *i
            .dst()
            .ok_or_else(|| TranslateError::Unsupported(i.name.into()))?;
        self.write_dst(&d, r)
    }

    /// Écrit un résultat `i32` dans la destination (VGPR ou SGPR).
    pub(crate) fn write_dst_i(&mut self, i: &Instruction, r: Val) -> TResult<()> {
        let d = *i
            .dst()
            .ok_or_else(|| TranslateError::Unsupported(i.name.into()))?;
        self.write_dst(&d, r)
    }

    pub(crate) fn write_dst_u(&mut self, i: &Instruction, r: Val) -> TResult<()> {
        self.write_dst_i(i, r)
    }

    /// Écrit un f32 en appliquant `omod`/`clamp`.
    pub(crate) fn write_dst_f(&mut self, i: &Instruction, r: Val) -> TResult<()> {
        self.finish_f32(i, r)
    }

    fn valu(&mut self, i: &Instruction) -> TResult<()> {
        let name = i.base_name();
        if i.mods.ext != super::inst::Ext::None {
            return self.valu_with_ext(i);
        }
        if name.starts_with("v_cmp") {
            return self.vcmp(i, name);
        }
        match name {
            "v_nop" => Ok(()),
            "v_mov_b32" => {
                let a = self.uargs(i, 1)?;
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.write_dst(&d, a[0])
            }
            "v_readfirstlane_b32" => {
                let a = self.uargs(i, 1)?;
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.spv.caps.insert(64);
                self.guarded(|t| {
                    let scope = t.cu(3);
                    let r = t.spv.val(338, Sc::U32, 1, &[scope.id, a[0].id]);
                    t.write_s(&d, r)
                })
            }
            "v_readlane_b32" => {
                let a = self.uargs(i, 2)?;
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.spv.caps.insert(65);
                self.guarded(|t| {
                    let scope = t.cu(3);
                    let r = t.spv.val(345, Sc::U32, 1, &[scope.id, a[0].id, a[1].id]);
                    t.write_s(&d, r)
                })
            }
            // --- échange de deux VGPR (actif seulement sous EXEC)
            "v_swap_b32" => {
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                let Src::Vgpr(sreg) = i.srcs()[0].src else {
                    return unsupported(i);
                };
                let old_dst = self.src_u32(&d)?;
                let svar = self.vvar(usize::from(sreg));
                let old_src = self.load_u32(svar);
                self.write_v(usize::from(sreg), old_dst);
                if let Src::Vgpr(dreg) = d.src
                    && dreg != sreg
                {
                    self.write_v(usize::from(dreg), old_src);
                }
                Ok(())
            }
            // --- permutation de lanes dans chaque groupe de 16 (RDNA)
            "v_permlane16_b32" => self.permlane(i, false),
            "v_permlanex16_b32" => self.permlane(i, true),
            // --- f16 empaqueté (VOP2) : D = S0*S1 + D
            "v_pk_fmac_f16" => self.pk_fmac_vop2(i),
            // --- flottants 32 bits
            "v_add_f32" => self.fbin(i, OP_FADD),
            "v_sub_f32" => self.fbin(i, OP_FSUB),
            "v_subrev_f32" => {
                let a = self.fargs(i, 2)?;
                let r = self.op2(OP_FSUB, Sc::F32, a[1], a[0]);
                self.finish_f32(i, r)
            }
            "v_mul_f32" | "v_mul_legacy_f32" => self.fbin(i, OP_FMUL),
            "v_min_f32" | "v_max_f32" => {
                let a = self.fargs(i, 2)?;
                let g = if name == "v_min_f32" { G_FMIN } else { G_FMAX };
                let r = self.glsl(Sc::F32, g, &[a[0], a[1]]);
                self.finish_f32(i, r)
            }
            "v_fmac_f32" => {
                let a = self.fargs(i, 2)?;
                let dst = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                let acc = self.src_f32(&Operand::new(dst.src, 1))?;
                let r = self.glsl(Sc::F32, G_FMA, &[a[0], a[1], acc]);
                self.finish_f32(i, r)
            }
            "v_fmamk_f32" => {
                // dst = src0 * K + vsrc1
                let s = i.srcs();
                let (a, k, b) = (
                    self.src_f32(&s[0])?,
                    self.src_f32(&s[1])?,
                    self.src_f32(&s[2])?,
                );
                let r = self.glsl(Sc::F32, G_FMA, &[a, k, b]);
                self.finish_f32(i, r)
            }
            "v_fmaak_f32" => {
                // dst = src0 * vsrc1 + K
                let s = i.srcs();
                let (a, b, k) = (
                    self.src_f32(&s[0])?,
                    self.src_f32(&s[1])?,
                    self.src_f32(&s[2])?,
                );
                let r = self.glsl(Sc::F32, G_FMA, &[a, b, k]);
                self.finish_f32(i, r)
            }
            "v_fma_f32" => {
                let a = self.fargs(i, 3)?;
                let r = self.glsl(Sc::F32, G_FMA, &[a[0], a[1], a[2]]);
                self.finish_f32(i, r)
            }
            "v_med3_f32" => {
                let a = self.fargs(i, 3)?;
                let (lo, hi) = (
                    self.glsl(Sc::F32, G_FMIN, &[a[0], a[1]]),
                    self.glsl(Sc::F32, G_FMAX, &[a[0], a[1]]),
                );
                let m = self.glsl(Sc::F32, G_FMIN, &[hi, a[2]]);
                let r = self.glsl(Sc::F32, G_FMAX, &[lo, m]);
                self.finish_f32(i, r)
            }
            "v_min3_f32" | "v_max3_f32" => {
                let a = self.fargs(i, 3)?;
                let g = if name == "v_min3_f32" { G_FMIN } else { G_FMAX };
                let t = self.glsl(Sc::F32, g, &[a[0], a[1]]);
                let r = self.glsl(Sc::F32, g, &[t, a[2]]);
                self.finish_f32(i, r)
            }
            "v_ldexp_f32" => {
                let (x, e) = (self.src_f32(&i.srcs()[0])?, self.src_u32(&i.srcs()[1])?);
                let ei = self.spv.bitcast(e, Sc::I32);
                let ids = [x.id, ei.id];
                let r = self.spv.glsl_op(Sc::F32, 1, G_LDEXP, &ids);
                self.finish_f32(i, r)
            }
            "v_rcp_f32" | "v_rcp_iflag_f32" => {
                let a = self.fargs(i, 1)?;
                let one = self.cf(1.0);
                let r = self.op2(OP_FDIV, Sc::F32, one, a[0]);
                self.finish_f32(i, r)
            }
            "v_rsq_f32" => self.fun1(i, G_RSQRT),
            "v_sqrt_f32" => self.fun1(i, G_SQRT),
            "v_exp_f32" => self.fun1(i, G_EXP2),
            "v_log_f32" => self.fun1(i, G_LOG2),
            "v_floor_f32" => self.fun1(i, G_FLOOR),
            "v_ceil_f32" => self.fun1(i, G_CEIL),
            "v_trunc_f32" => self.fun1(i, G_TRUNC),
            "v_fract_f32" => self.fun1(i, G_FRACT),
            "v_rndne_f32" => self.fun1(i, G_RNDNE),
            "v_sin_f32" | "v_cos_f32" => {
                // Les instructions matérielles travaillent en tours : sin(2π·x).
                let a = self.fargs(i, 1)?;
                let tau = self.cf(std::f32::consts::TAU);
                let x = self.op2(OP_FMUL, Sc::F32, a[0], tau);
                let r = self.glsl(
                    Sc::F32,
                    if name == "v_sin_f32" { G_SIN } else { G_COS },
                    &[x],
                );
                self.finish_f32(i, r)
            }
            // --- conversions
            "v_cvt_f32_i32" | "v_cvt_f32_u32" => {
                let a = self.uargs(i, 1)?;
                let src = if name.ends_with("i32") {
                    self.spv.bitcast(a[0], Sc::I32)
                } else {
                    a[0]
                };
                let r = self.spv.val(
                    if name.ends_with("i32") {
                        OP_CVT_S2F
                    } else {
                        OP_CVT_U2F
                    },
                    Sc::F32,
                    1,
                    &[src.id],
                );
                self.finish_f32(i, r)
            }
            "v_cvt_i32_f32" => {
                let a = self.fargs(i, 1)?;
                let r = self.spv.val(OP_CVT_F2S, Sc::I32, 1, &[a[0].id]);
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.write_dst(&d, r)
            }
            "v_cvt_u32_f32" => {
                let a = self.fargs(i, 1)?;
                let r = self.spv.val(OP_CVT_F2U, Sc::U32, 1, &[a[0].id]);
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.write_dst(&d, r)
            }
            "v_cvt_f32_ubyte0" | "v_cvt_f32_ubyte1" | "v_cvt_f32_ubyte2" | "v_cvt_f32_ubyte3" => {
                let a = self.uargs(i, 1)?;
                let k = u32::from(name.as_bytes()[name.len() - 1] - b'0') * 8;
                let (off, w) = (self.cu(k), self.cu(8));
                let b = self
                    .spv
                    .val(OP_BFUEXT, Sc::U32, 1, &[a[0].id, off.id, w.id]);
                let r = self.spv.val(OP_CVT_U2F, Sc::F32, 1, &[b.id]);
                self.finish_f32(i, r)
            }
            "v_cvt_f16_f32" => {
                let a = self.fargs(i, 1)?;
                let z = self.cf(0.0);
                let v2 = self.spv.construct(Sc::F32, &[a[0].id, z.id]);
                let r = self.spv.glsl_op(Sc::U32, 1, G_PACK_HALF, &[v2.id]);
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.write_dst(&d, r)
            }
            "v_cvt_f32_f16" => {
                let a = self.uargs(i, 1)?;
                let c = self.cu(0xFFFF);
                let h = self.op2(OP_AND, Sc::U32, a[0], c);
                let v2 = self.spv.glsl_op(Sc::F32, 2, G_UNPACK_HALF, &[h.id]);
                let r = self.spv.extract(v2, 0);
                self.finish_f32(i, r)
            }
            "v_cvt_pkrtz_f16_f32" => {
                let a = self.fargs(i, 2)?;
                let v2 = self.spv.construct(Sc::F32, &[a[0].id, a[1].id]);
                let r = self.spv.glsl_op(Sc::U32, 1, G_PACK_HALF, &[v2.id]);
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.write_dst(&d, r)
            }
            // --- entiers
            "v_not_b32" => {
                let a = self.uargs(i, 1)?;
                let r = self.op1(OP_NOT, Sc::U32, a[0]);
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.write_dst(&d, r)
            }
            "v_bfrev_b32" => {
                let a = self.uargs(i, 1)?;
                let r = self.op1(OP_BITREV, Sc::U32, a[0]);
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.write_dst(&d, r)
            }
            "v_ffbh_u32" => {
                let a = self.uargs(i, 1)?;
                let msb = self.glsl(Sc::I32, G_FIND_UMSB, &[a[0]]);
                let msb = self.spv.bitcast(msb, Sc::U32);
                let c31 = self.cu(31);
                let lz = self.op2(OP_ISUB, Sc::U32, c31, msb);
                let z = self.cu(0);
                let is0 = self.op2(OP_IEQ, Sc::Bool, a[0], z);
                let m1 = self.cu(u32::MAX);
                let r = self.select(is0, m1, lz);
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.write_dst(&d, r)
            }
            "v_add_nc_u32" => self.ibin(i, OP_IADD),
            "v_sub_nc_u32" => self.ibin(i, OP_ISUB),
            "v_subrev_nc_u32" => {
                let a = self.uargs(i, 2)?;
                let r = self.op2(OP_ISUB, Sc::U32, a[1], a[0]);
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.write_dst(&d, r)
            }
            "v_and_b32" => self.ibin(i, OP_AND),
            "v_or_b32" => self.ibin(i, OP_OR),
            "v_xor_b32" => self.ibin(i, OP_XOR),
            "v_xnor_b32" => {
                let a = self.uargs(i, 2)?;
                let t = self.op2(OP_XOR, Sc::U32, a[0], a[1]);
                let r = self.op1(OP_NOT, Sc::U32, t);
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.write_dst(&d, r)
            }
            "v_lshlrev_b32" | "v_lshrrev_b32" | "v_ashrrev_i32" => {
                // opérandes inversés : dst = src1 <op> (src0 & 31)
                let a = self.uargs(i, 2)?;
                let m31 = self.cu(31);
                let sh = self.op2(OP_AND, Sc::U32, a[0], m31);
                let r = match name {
                    "v_lshlrev_b32" => self.op2(OP_SHL, Sc::U32, a[1], sh),
                    "v_lshrrev_b32" => self.op2(OP_SHR, Sc::U32, a[1], sh),
                    _ => {
                        let x = self.spv.bitcast(a[1], Sc::I32);
                        self.spv.val(OP_SAR, Sc::I32, 1, &[x.id, sh.id])
                    }
                };
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.write_dst(&d, r)
            }
            "v_mul_lo_u32" => self.ibin(i, OP_IMUL),
            "v_mul_hi_u32" | "v_mul_hi_i32" => {
                let a = self.uargs(i, 2)?;
                let r = self.mul_hi(a[0], a[1], name.ends_with("i32"));
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.write_dst(&d, r)
            }
            "v_mul_u32_u24" | "v_mul_i32_i24" | "v_mad_u32_u24" | "v_mad_i32_i24" => {
                let signed = name.contains("i24");
                let mad = name.starts_with("v_mad");
                let a = self.uargs(i, if mad { 3 } else { 2 })?;
                let (z, w) = (self.cu(0), self.cu(24));
                let ext = |t: &mut Self, v: Val| {
                    if signed {
                        let vi = t.spv.bitcast(v, Sc::I32);
                        let r = t.spv.val(OP_BFSEXT, Sc::I32, 1, &[vi.id, z.id, w.id]);
                        t.spv.bitcast(r, Sc::U32)
                    } else {
                        t.spv.val(OP_BFUEXT, Sc::U32, 1, &[v.id, z.id, w.id])
                    }
                };
                let (x, y) = (ext(self, a[0]), ext(self, a[1]));
                let mut r = self.op2(OP_IMUL, Sc::U32, x, y);
                if mad {
                    r = self.op2(OP_IADD, Sc::U32, r, a[2]);
                }
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.write_dst(&d, r)
            }
            "v_min_i32" => self.imin_max(i, G_SMIN, true),
            "v_max_i32" => self.imin_max(i, G_SMAX, true),
            "v_min_u32" => self.imin_max(i, G_UMIN, false),
            "v_max_u32" => self.imin_max(i, G_UMAX, false),
            "v_med3_i32" | "v_med3_u32" | "v_min3_i32" | "v_max3_i32" | "v_min3_u32"
            | "v_max3_u32" => {
                let signed = name.ends_with("i32");
                let sc = if signed { Sc::I32 } else { Sc::U32 };
                let a = self.uargs(i, 3)?;
                let v: Vec<Val> = a.iter().map(|&x| self.spv.bitcast(x, sc)).collect();
                let (mn, mx) = if signed {
                    (G_SMIN, G_SMAX)
                } else {
                    (G_UMIN, G_UMAX)
                };
                let r = if name.starts_with("v_med3") {
                    let (lo, hi) = (
                        self.glsl(sc, mn, &[v[0], v[1]]),
                        self.glsl(sc, mx, &[v[0], v[1]]),
                    );
                    let m = self.glsl(sc, mn, &[hi, v[2]]);
                    self.glsl(sc, mx, &[lo, m])
                } else {
                    let g = if name.starts_with("v_min3") { mn } else { mx };
                    let t = self.glsl(sc, g, &[v[0], v[1]]);
                    self.glsl(sc, g, &[t, v[2]])
                };
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.write_dst(&d, r)
            }
            "v_bfe_u32" | "v_bfe_i32" => {
                let a = self.uargs(i, 3)?;
                let (m31, m1f) = (self.cu(31), self.cu(31));
                let off = self.op2(OP_AND, Sc::U32, a[1], m31);
                let w = self.op2(OP_AND, Sc::U32, a[2], m1f);
                let r = if name == "v_bfe_u32" {
                    self.spv
                        .val(OP_BFUEXT, Sc::U32, 1, &[a[0].id, off.id, w.id])
                } else {
                    let x = self.spv.bitcast(a[0], Sc::I32);
                    let r = self.spv.val(OP_BFSEXT, Sc::I32, 1, &[x.id, off.id, w.id]);
                    self.spv.bitcast(r, Sc::U32)
                };
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.write_dst(&d, r)
            }
            "v_bfi_b32" => {
                // (a & b) | (~a & c)
                let a = self.uargs(i, 3)?;
                let t1 = self.op2(OP_AND, Sc::U32, a[0], a[1]);
                let na = self.op1(OP_NOT, Sc::U32, a[0]);
                let t2 = self.op2(OP_AND, Sc::U32, na, a[2]);
                let r = self.op2(OP_OR, Sc::U32, t1, t2);
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.write_dst(&d, r)
            }
            "v_alignbit_b32" | "v_alignbyte_b32" => {
                // ({a,b} >> shift)[31:0]
                let a = self.uargs(i, 3)?;
                let (m31, c32) = (self.cu(31), self.cu(32));
                let mut sh = self.op2(OP_AND, Sc::U32, a[2], m31);
                if name == "v_alignbyte_b32" {
                    let (c3, c8) = (self.cu(3), self.cu(8));
                    let m = self.op2(OP_AND, Sc::U32, a[2], c3);
                    sh = self.op2(OP_IMUL, Sc::U32, m, c8);
                }
                let lo = self.op2(OP_SHR, Sc::U32, a[1], sh);
                let inv = self.op2(OP_ISUB, Sc::U32, c32, sh);
                let hi_raw = self.op2(OP_SHL, Sc::U32, a[0], inv);
                let zero = self.cu(0);
                let is0 = self.op2(OP_IEQ, Sc::Bool, sh, zero);
                let hi = self.select(is0, zero, hi_raw);
                let r = self.op2(OP_OR, Sc::U32, lo, hi);
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.write_dst(&d, r)
            }
            "v_lshl_add_u32" | "v_lshl_or_b32" | "v_add3_u32" | "v_and_or_b32" | "v_or3_b32"
            | "v_xad_u32" => {
                let a = self.uargs(i, 3)?;
                let m31 = self.cu(31);
                let r = match name {
                    "v_lshl_add_u32" | "v_lshl_or_b32" => {
                        let sh = self.op2(OP_AND, Sc::U32, a[1], m31);
                        let t = self.op2(OP_SHL, Sc::U32, a[0], sh);
                        self.op2(
                            if name == "v_lshl_add_u32" {
                                OP_IADD
                            } else {
                                OP_OR
                            },
                            Sc::U32,
                            t,
                            a[2],
                        )
                    }
                    "v_add3_u32" => {
                        let t = self.op2(OP_IADD, Sc::U32, a[0], a[1]);
                        self.op2(OP_IADD, Sc::U32, t, a[2])
                    }
                    "v_and_or_b32" => {
                        let t = self.op2(OP_AND, Sc::U32, a[0], a[1]);
                        self.op2(OP_OR, Sc::U32, t, a[2])
                    }
                    "v_or3_b32" => {
                        let t = self.op2(OP_OR, Sc::U32, a[0], a[1]);
                        self.op2(OP_OR, Sc::U32, t, a[2])
                    }
                    _ => {
                        let t = self.op2(OP_XOR, Sc::U32, a[0], a[1]);
                        self.op2(OP_IADD, Sc::U32, t, a[2])
                    }
                };
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.write_dst(&d, r)
            }
            "v_cndmask_b32" => {
                let s = i.srcs();
                if s.len() < 3 {
                    return unsupported(i);
                }
                let has_mods = s.iter().any(|o| o.neg || o.abs);
                let (a, b) = if has_mods {
                    let (x, y) = (self.src_f32(&s[0])?, self.src_f32(&s[1])?);
                    (x, y)
                } else {
                    (self.src_u32(&s[0])?, self.src_u32(&s[1])?)
                };
                let m = self.mask_lane(&s[2])?;
                let r = self.select(m, b, a);
                let d = *i
                    .dst()
                    .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                self.write_dst(&d, r)
            }
            "v_add_co_u32" | "v_sub_co_u32" | "v_subrev_co_u32" | "v_add_co_ci_u32"
            | "v_sub_co_ci_u32" | "v_subrev_co_ci_u32" => self.carry_op(i, name),
            _ => self.valu_ext(i, name),
        }
    }

    fn carry_op(&mut self, i: &Instruction, name: &str) -> TResult<()> {
        let ops = &i.operands;
        if ops.len() < 4 {
            return unsupported(i);
        }
        let (d, d2) = (ops[0], ops[1]);
        let s = &ops[2..];
        let (mut a, mut b) = (self.src_u32(&s[0])?, self.src_u32(&s[1])?);
        let ci = name.contains("_ci_");
        let sub = name.contains("sub");
        if name.contains("subrev") {
            std::mem::swap(&mut a, &mut b);
        }
        let cin = if ci {
            let m = self.mask_lane(&s[2])?;
            let (one, zero) = (self.cu(1), self.cu(0));
            Some(self.select(m, one, zero))
        } else {
            None
        };
        let op = if sub { OP_ISUB } else { OP_IADD };
        let t = self.op2(op, Sc::U32, a, b);
        let (r, carry) = match cin {
            None => {
                let c = if sub {
                    self.op2(OP_ULT, Sc::Bool, a, b)
                } else {
                    self.op2(OP_ULT, Sc::Bool, t, a)
                };
                (t, c)
            }
            Some(cin) => {
                let r = self.op2(op, Sc::U32, t, cin);
                let (c1, c2) = if sub {
                    (
                        self.op2(OP_ULT, Sc::Bool, a, b),
                        self.op2(OP_ULT, Sc::Bool, t, cin),
                    )
                } else {
                    (
                        self.op2(OP_ULT, Sc::Bool, t, a),
                        self.op2(OP_ULT, Sc::Bool, r, t),
                    )
                };
                (r, self.bool_or(c1, c2))
            }
        };
        self.write_dst(&d, r)?;
        self.write_mask(&d2, carry)
    }

    /// `v_cmp_*` / `v_cmpx_*` (f32, i32, u32).
    fn vcmp(&mut self, i: &Instruction, name: &str) -> TResult<()> {
        let is_x = name.starts_with("v_cmpx_");
        let rest = name
            .trim_start_matches("v_cmpx_")
            .trim_start_matches("v_cmp_");
        let (rel, ty) = rest
            .rsplit_once('_')
            .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
        let s = i.srcs();
        if rel == "class" || matches!(ty, "f16" | "i16" | "u16" | "f64" | "i64" | "u64") {
            return self.vcmp_ext(i, is_x, rel, ty);
        }
        if s.len() < 2 {
            return unsupported(i);
        }
        let bit: Val = match ty {
            "f32" => {
                let (a, b) = (self.src_f32(&s[0])?, self.src_f32(&s[1])?);
                let op = match rel {
                    "lt" => 184,
                    "eq" => 180,
                    "le" => 188,
                    "gt" => 186,
                    "lg" => 182,
                    "ge" => 190,
                    "nge" => 185,
                    "nlg" => 181,
                    "ngt" => 189,
                    "nle" => 187,
                    "neq" => 183,
                    "nlt" => 191,
                    "o" | "u" => {
                        let (na, nb) = (self.op1(156, Sc::Bool, a), self.op1(156, Sc::Bool, b));
                        let any = self.bool_or(na, nb);
                        let r = if rel == "u" { any } else { self.bool_not(any) };
                        return self.vcmp_write(i, is_x, r);
                    }
                    "f" | "tru" => {
                        let v = Val {
                            id: self.spv.c_bool(rel == "tru"),
                            sc: Sc::Bool,
                            n: 1,
                        };
                        return self.vcmp_write(i, is_x, v);
                    }
                    _ => return unsupported(i),
                };
                self.op2(op, Sc::Bool, a, b)
            }
            "i32" | "u32" => {
                let signed = ty == "i32";
                let (a, b) = (self.src_u32(&s[0])?, self.src_u32(&s[1])?);
                if rel == "f" || rel == "t" {
                    Val {
                        id: self.spv.c_bool(rel == "t"),
                        sc: Sc::Bool,
                        n: 1,
                    }
                } else {
                    let op = Self::cmp_op(signed, rel)
                        .ok_or_else(|| TranslateError::Unsupported(name.into()))?;
                    let (a, b) = if signed {
                        (self.spv.bitcast(a, Sc::I32), self.spv.bitcast(b, Sc::I32))
                    } else {
                        (a, b)
                    };
                    self.op2(op, Sc::Bool, a, b)
                }
            }
            _ => return unsupported(i),
        };
        self.vcmp_write(i, is_x, bit)
    }

    pub(crate) fn vcmp_write(&mut self, i: &Instruction, is_x: bool, bit: Val) -> TResult<()> {
        if is_x {
            // v_cmpx : écrit EXEC.
            let exec = Operand::new(Src::ExecLo, self.wave.mask_dwords());
            return self.write_mask(&exec, bit);
        }
        let d = *i
            .dst()
            .ok_or_else(|| TranslateError::Unsupported(i.name.into()))?;
        self.write_mask(&d, bit)
    }
}
