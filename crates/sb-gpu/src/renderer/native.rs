//! Pipelines graphiques / compute **natifs RDNA 2** (`ShaderFormat::Rdna2Native`).
//!
//! Un pipeline natif a son propre `VkDescriptorSetLayout`, dérivé des liaisons réellement
//! utilisées par les modules SPIR-V traduits (voir `rdna2_native` et `docs/rdna2_pipeline.md`) :
//!
//! * liaison `0` : SSBO « user data » (les mots des user-SGPR, communs à tous les étages) ;
//! * liaisons `1..=32` (VS, CS) / `33..=64` (PS) : une liaison par ressource déclarée
//!   (V# → `STORAGE_BUFFER`, T# → `SAMPLED_IMAGE`, S# → `SAMPLER`).
//!
//! Les ressources sont fournies **par commande** (`NativeDrawCmd` / `NativeDispatchCmd`) : le
//! HLE résout les V#/T#/S# lus en mémoire en contenus de tampons, images créées par le bridge
//! (`create_native_image`) et descriptions d'échantillonneurs. Les tampons sont des copies
//! (copie entrante) ; après un dispatch, leur contenu est renvoyé pour recopie sortante.

use std::collections::{BTreeMap, HashMap};

use super::*;
use crate::rdna2_native::{
    NativeBindingUse, NativeShader, NativeShaderMeta, NativeStage, USER_DATA_BINDING,
};

/// Description d'un échantillonneur Vulkan issue d'un S# (ou de valeurs par défaut).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NativeSamplerDesc {
    pub mag_filter: vk::Filter,
    pub min_filter: vk::Filter,
    pub mipmap_mode: vk::SamplerMipmapMode,
    pub address_u: vk::SamplerAddressMode,
    pub address_v: vk::SamplerAddressMode,
    pub address_w: vk::SamplerAddressMode,
    pub mip_lod_bias: f32,
    /// `<= 1.0` : anisotropie désactivée.
    pub max_anisotropy: f32,
    pub compare_op: Option<vk::CompareOp>,
    pub min_lod: f32,
    pub max_lod: f32,
    pub border_color: vk::BorderColor,
    pub unnormalized: bool,
}

impl Default for NativeSamplerDesc {
    fn default() -> Self {
        Self {
            mag_filter: vk::Filter::NEAREST,
            min_filter: vk::Filter::NEAREST,
            mipmap_mode: vk::SamplerMipmapMode::NEAREST,
            address_u: vk::SamplerAddressMode::CLAMP_TO_EDGE,
            address_v: vk::SamplerAddressMode::CLAMP_TO_EDGE,
            address_w: vk::SamplerAddressMode::CLAMP_TO_EDGE,
            mip_lod_bias: 0.0,
            max_anisotropy: 1.0,
            compare_op: None,
            min_lod: 0.0,
            max_lod: 15.0,
            border_color: vk::BorderColor::FLOAT_TRANSPARENT_BLACK,
            unnormalized: false,
        }
    }
}

/// Résultat d'un dispatch natif : contenu relu après exécution, indexé comme
/// `NativeShaderMeta::resources`.
#[derive(Debug, Clone, Default)]
pub struct NativeDispatchOutput {
    /// Octets des V# (`Some`) après exécution.
    pub buffers: Vec<Option<Vec<u8>>>,
    /// Texels linéaires serrés des images liées en `storage_image` (`Some`) après exécution.
    pub images: Vec<Option<Vec<u8>>>,
}

/// Contenu d'une ressource résolue pour une commande.
#[derive(Debug, Clone)]
pub enum NativeBinding {
    /// Descripteur non résolu : une ressource de repli est liée (zéros / texture blanche).
    Unbound,
    /// Copie des octets du V# (`num_records * stride`, borné à la ressource).
    Buffer(Vec<u8>),
    /// Image créée par `create_native_image` + swizzle de composants issu du T#.
    Image {
        image_id: usize,
        swizzle: [vk::ComponentSwizzle; 4],
    },
    Sampler(NativeSamplerDesc),
}

/// État d'un étage pour une commande : mots des user-SGPR + ressources (indexées comme
/// `NativeShaderMeta::resources`).
#[derive(Debug, Clone, Default)]
pub struct NativeStageState {
    pub user_data: Vec<u32>,
    pub bindings: Vec<NativeBinding>,
    /// Stride matériel (octets) par ressource tampon (`V#.stride` ou `vb.stride_in_bytes`).
    /// Transmis dans `user_data[32 + binding]` pour les instructions `idxen` dynamiques.
    pub buffer_strides: Vec<u32>,
}

/// `Draw` natif (VS + PS), indexé (`indexed = Some((first_index, vertex_offset))`) ou non.
#[derive(Debug, Clone)]
pub struct NativeDrawCmd {
    pub pipeline_id: usize,
    pub vertex_count: u32,
    pub instance_count: u32,
    pub first_vertex: u32,
    pub first_instance: u32,
    pub indexed: Option<(u32, i32)>,
    /// Primitive RECT_LIST de console (3 sommets = 3 coins d'un rectangle) : émulée par un shader
    /// de géométrie (`crate::rect_gs`), voir `docs/rdna2_pipeline.md`.
    pub rect_list: bool,
    /// `D3D_PRIMITIVE_TOPOLOGY` du draw (0 = non définie = liste de triangles). Ignorée pour une
    /// RECT_LIST (entrée Vulkan `TRIANGLE_LIST`).
    pub topology: u32,
    pub vs: NativeStageState,
    pub ps: NativeStageState,
}

/// `Dispatch` natif (CS).
#[derive(Debug, Clone)]
pub struct NativeDispatchCmd {
    pub pipeline_id: usize,
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub cs: NativeStageState,
}

/// Dimension d'une image native (mip 0 uniquement).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NativeImageDim {
    D2,
    /// Tableau de `depth` couches 2D.
    D2Array,
    /// Image 3D de profondeur `depth`.
    D3,
}

/// Image créée à la demande du bridge pour un T# (contenu linéaire, mip 0). `depth` = nombre de
/// couches (`D2Array`) ou profondeur (`D3`), 1 pour `D2`.
pub struct NativeImage {
    gpu: Arc<GpuContext>,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub dim: NativeImageDim,
    pub format: vk::Format,
    pub(super) image: vk::Image,
    memory: vk::DeviceMemory,
    texel_bytes: u32,
    /// Layout courant au repos : `UNDEFINED` avant le premier téléversement, puis
    /// `SHADER_READ_ONLY_OPTIMAL` (les images de stockage y reviennent après chaque dispatch).
    pub(super) layout: vk::ImageLayout,
    /// Le format permet l'usage `STORAGE` (image de stockage).
    storage_capable: bool,
}

impl NativeImage {
    fn layers(&self) -> u32 {
        if self.dim == NativeImageDim::D2Array {
            self.depth
        } else {
            1
        }
    }
    fn byte_len(&self) -> usize {
        (self.width as usize)
            * (self.height as usize)
            * (self.depth as usize)
            * self.texel_bytes as usize
    }
}

impl Drop for NativeImage {
    fn drop(&mut self) {
        // SAFETY: destruction ordonnée de l'image Vulkan.
        unsafe {
            let _ = self.gpu.device.device_wait_idle();
            self.gpu.device.destroy_image(self.image, None);
            self.gpu.device.free_memory(self.memory, None);
        }
    }
}

struct NativeStageInfo {
    stage: NativeStage,
    meta: NativeShaderMeta,
    bindings: Vec<NativeBindingUse>,
    inline_samplers: Vec<(u32, NativeSamplerDesc)>,
    /// Emplacements `paramN` écrits par un VS (interface du shader de géométrie RECT_LIST).
    vs_params: Vec<u32>,
}

/// Décode les champs d'adressage et de filtrage d'un descripteur `S#` GFX10/RDNA 2 (4 dwords)
/// vers [`NativeSamplerDesc`].
fn decode_inline_sampler_desc(words: [u32; 4]) -> NativeSamplerDesc {
    let addr = |mode: u32| match mode {
        0 => vk::SamplerAddressMode::REPEAT,
        1 => vk::SamplerAddressMode::MIRRORED_REPEAT,
        2 | 3 => vk::SamplerAddressMode::CLAMP_TO_EDGE,
        4 | 5 => vk::SamplerAddressMode::MIRROR_CLAMP_TO_EDGE,
        6 | 7 => vk::SamplerAddressMode::CLAMP_TO_BORDER,
        _ => vk::SamplerAddressMode::CLAMP_TO_EDGE,
    };
    let w0 = words[0];
    let w2 = words[2];
    let mag_linear = ((w2 >> 20) & 0x3) >= 2;
    let min_linear = ((w2 >> 22) & 0x3) >= 2;
    let mip_linear = ((w2 >> 26) & 0x3) >= 2;
    NativeSamplerDesc {
        address_u: addr(w0 & 0x7),
        address_v: addr((w0 >> 3) & 0x7),
        address_w: addr((w0 >> 6) & 0x7),
        mag_filter: if mag_linear {
            vk::Filter::LINEAR
        } else {
            vk::Filter::NEAREST
        },
        min_filter: if min_linear {
            vk::Filter::LINEAR
        } else {
            vk::Filter::NEAREST
        },
        mipmap_mode: if mip_linear {
            vk::SamplerMipmapMode::LINEAR
        } else {
            vk::SamplerMipmapMode::NEAREST
        },
        ..NativeSamplerDesc::default()
    }
}

/// Layout et liaisons d'un pipeline natif.
pub(crate) struct NativePipelineInfo {
    gpu: Arc<GpuContext>,
    set_layout: vk::DescriptorSetLayout,
    stages: Vec<NativeStageInfo>,
    /// Sources de la variante RECT_LIST (pipelines graphiques seulement).
    rect: Option<RectSource>,
}

/// SPIR-V et configuration nécessaires pour créer (à la demande) la variante RECT_LIST.
struct RectSource {
    vs_spv: Vec<u32>,
    ps_spv: Vec<u32>,
    cfg: GraphicsPipelineConfig,
}

/// Clé d'une variante de pipeline natif : `(pipeline, topologie Vulkan, RECT_LIST, restart)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct NativeVariantKey {
    pub pid: usize,
    /// Valeur brute de `vk::PrimitiveTopology`.
    pub topology: i32,
    pub rect: bool,
    pub restart: bool,
}

/// Variante d'un pipeline natif (autre topologie et/ou RECT_LIST par shader de géométrie).
pub(crate) struct NativeVariantPipeline {
    gpu: Arc<GpuContext>,
    pipeline: vk::Pipeline,
}

impl NativeVariantPipeline {
    pub(crate) fn pipeline(&self) -> vk::Pipeline {
        self.pipeline
    }
}

impl Drop for NativeVariantPipeline {
    fn drop(&mut self) {
        // SAFETY: pipeline créé par `ensure_native_variant`, GPU inactif au démontage.
        unsafe { self.gpu.device.destroy_pipeline(self.pipeline, None) };
    }
}

/// Table `D3D_PRIMITIVE_TOPOLOGY` -> topologie Vulkan (sans extension) : listes, bandes,
/// éventail natif, variantes d'adjacence (nécessitent `geometryShader`). `None` : patch lists
/// (33..=64, tessellation absente des pipelines natifs) et valeurs inconnues.
pub(crate) fn d3d_topology_to_vk(t: u32) -> Option<vk::PrimitiveTopology> {
    use vk::PrimitiveTopology as T;
    Some(match t {
        0 | 4 => T::TRIANGLE_LIST,
        1 => T::POINT_LIST,
        2 => T::LINE_LIST,
        3 => T::LINE_STRIP,
        5 => T::TRIANGLE_STRIP,
        6 => T::TRIANGLE_FAN,
        10 => T::LINE_LIST_WITH_ADJACENCY,
        11 => T::LINE_STRIP_WITH_ADJACENCY,
        12 => T::TRIANGLE_LIST_WITH_ADJACENCY,
        13 => T::TRIANGLE_STRIP_WITH_ADJACENCY,
        _ => return None,
    })
}

/// Topologies où `primitiveRestartEnable` est autorisé sans extension (bandes / éventail).
pub(crate) fn topology_allows_restart(t: vk::PrimitiveTopology) -> bool {
    use vk::PrimitiveTopology as T;
    matches!(
        t,
        T::LINE_STRIP
            | T::TRIANGLE_STRIP
            | T::TRIANGLE_FAN
            | T::LINE_STRIP_WITH_ADJACENCY
            | T::TRIANGLE_STRIP_WITH_ADJACENCY
    )
}

fn topology_needs_geometry_shader(t: vk::PrimitiveTopology) -> bool {
    use vk::PrimitiveTopology as T;
    matches!(
        t,
        T::LINE_LIST_WITH_ADJACENCY
            | T::LINE_STRIP_WITH_ADJACENCY
            | T::TRIANGLE_LIST_WITH_ADJACENCY
            | T::TRIANGLE_STRIP_WITH_ADJACENCY
    )
}

/// Clé de variante normalisée d'un draw ; `None` = le pipeline de base (liste de triangles, sans
/// restart) convient. Pour une RECT_LIST l'entrée est toujours `TRIANGLE_LIST` (le GS fait le
/// reste) et le restart est ignoré.
pub(crate) fn variant_key_for(
    pid: usize,
    d3d_topology: u32,
    rect: bool,
    cut_restart: bool,
) -> Option<NativeVariantKey> {
    let topo = if rect {
        vk::PrimitiveTopology::TRIANGLE_LIST
    } else {
        // patch lists / inconnues : repli sur la liste de triangles (avertissement ailleurs)
        d3d_topology_to_vk(d3d_topology).unwrap_or(vk::PrimitiveTopology::TRIANGLE_LIST)
    };
    let restart = !rect && cut_restart && topology_allows_restart(topo);
    if !rect && !restart && topo == vk::PrimitiveTopology::TRIANGLE_LIST {
        return None;
    }
    Some(NativeVariantKey {
        pid,
        topology: topo.as_raw(),
        rect,
        restart,
    })
}

impl Drop for NativePipelineInfo {
    fn drop(&mut self) {
        // SAFETY: le layout n'est plus référencé (pipelines détruits avant, GPU inactif).
        unsafe {
            self.gpu
                .device
                .destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}

/// Objets Vulkan temporaires d'une commande, libérés après la fin d'exécution GPU.
#[derive(Default)]
pub(crate) struct NativeTemp {
    buffers: Vec<(vk::Buffer, vk::DeviceMemory)>,
    views: Vec<vk::ImageView>,
    samplers: Vec<vk::Sampler>,
    /// `(indice de ressource, mémoire, longueur d'origine)` des tampons à relire.
    readbacks: Vec<(usize, vk::DeviceMemory, usize)>,
    /// Images liées en `storage_image` : `(indice de ressource, identifiant d'image)`.
    storage_images: Vec<(usize, usize)>,
}

/// Octets par texel des formats que le bridge sait téléverser.
pub fn native_format_texel_bytes(f: vk::Format) -> Option<u32> {
    use vk::Format as F;
    Some(match f {
        F::R8_UNORM | F::R8_SNORM | F::R8_UINT | F::R8_SINT => 1,
        F::R8G8_UNORM | F::R8G8_SNORM | F::R8G8_UINT | F::R8G8_SINT => 2,
        F::R16_SFLOAT | F::R16_UNORM | F::R16_UINT | F::R16_SINT => 2,
        F::R8G8B8A8_UNORM
        | F::R8G8B8A8_SRGB
        | F::R8G8B8A8_SNORM
        | F::R8G8B8A8_UINT
        | F::R8G8B8A8_SINT
        | F::B8G8R8A8_UNORM
        | F::B8G8R8A8_SRGB => 4,
        F::R16G16_SFLOAT
        | F::R16G16_UNORM
        | F::R32_SFLOAT
        | F::R32_UINT
        | F::R32_SINT
        | F::A2B10G10R10_UNORM_PACK32
        | F::B10G11R11_UFLOAT_PACK32 => 4,
        F::R16G16B16A16_SFLOAT | F::R16G16B16A16_UNORM | F::R32G32_SFLOAT => 8,
        F::R32G32B32A32_SFLOAT => 16,
        _ => return None,
    })
}

fn stage_flags(s: NativeStage) -> vk::ShaderStageFlags {
    match s {
        NativeStage::Vertex => vk::ShaderStageFlags::VERTEX,
        NativeStage::Pixel => vk::ShaderStageFlags::FRAGMENT,
        NativeStage::Compute => vk::ShaderStageFlags::COMPUTE,
    }
}

fn descriptor_type(kind: &str) -> Result<vk::DescriptorType, String> {
    match kind {
        "storage_buffer" => Ok(vk::DescriptorType::STORAGE_BUFFER),
        "sampled_image" => Ok(vk::DescriptorType::SAMPLED_IMAGE),
        "storage_image" => Ok(vk::DescriptorType::STORAGE_IMAGE),
        "sampler" => Ok(vk::DescriptorType::SAMPLER),
        other => Err(format!(
            "liaison `{other}` non supportée par les pipelines natifs"
        )),
    }
}

fn load_stage(blob: &[u8], want: NativeStage) -> Result<(NativeStageInfo, Vec<u32>, bool), String> {
    let sh = NativeShader::parse(blob).map_err(|e| e.to_string())?;
    if sh.meta.stage != want {
        return Err(format!(
            "étage {:?} fourni, {want:?} attendu",
            sh.meta.stage
        ));
    }
    let t = sh.translate().map_err(|e| e.to_string())?;
    let inline_samplers = t
        .info
        .inline_samplers
        .iter()
        .map(|s| (s.binding, decode_inline_sampler_desc(s.words)))
        .collect();
    Ok((
        NativeStageInfo {
            stage: want,
            meta: sh.meta,
            bindings: t.bindings,
            inline_samplers,
            vs_params: t.info.vs_params.clone(),
        },
        t.spirv,
        t.info.uses_exec_mask,
    ))
}

impl VulkanRenderer {
    // ------------------------------------------------------------ images

    /// Crée (une fois) l'image 1×1 liée à la place d'un T# de stockage illisible.
    fn ensure_native_fallback_storage(&mut self) -> Result<usize, String> {
        if let Some(id) = self.native_fallback_storage
            && matches!(self.native_images.get(id), Some(Some(_)))
        {
            return Ok(id);
        }
        let id = self.create_native_image(1, 1, vk::Format::R32_UINT, &[0u8; 4])?;
        self.native_fallback_storage = Some(id);
        Ok(id)
    }

    /// Crée une image 2D (mip 0) de `format` et y téléverse `data` (pixels linéaires serrés,
    /// `width * height * texel_bytes` octets). Renvoie son identifiant.
    pub fn create_native_image(
        &mut self,
        width: u32,
        height: u32,
        format: vk::Format,
        data: &[u8],
    ) -> Result<usize, String> {
        self.create_native_image_dim(width, height, 1, NativeImageDim::D2, format, data)
    }

    /// Crée une image 2D, 2D array (`depth` couches) ou 3D (`depth` tranches) de `format` et y
    /// téléverse `data` (texels linéaires serrés, couche/tranche après couche/tranche). L'image
    /// peut aussi servir d'image de stockage (`STORAGE`) si le format le permet.
    pub fn create_native_image_dim(
        &mut self,
        width: u32,
        height: u32,
        depth: u32,
        dim: NativeImageDim,
        format: vk::Format,
        data: &[u8],
    ) -> Result<usize, String> {
        let texel_bytes = native_format_texel_bytes(format)
            .ok_or_else(|| format!("format {format:?} non supporté pour les images natives"))?;
        let max_depth = 2048;
        if width == 0
            || height == 0
            || width > 16384
            || height > 16384
            || depth == 0
            || depth > max_depth
            || (dim == NativeImageDim::D2 && depth != 1)
        {
            return Err(format!(
                "dimensions d'image invalides {width}x{height}x{depth} ({dim:?})"
            ));
        }
        let expected =
            (width as usize) * (height as usize) * (depth as usize) * texel_bytes as usize;
        if data.len() != expected {
            return Err(format!(
                "données d'image : {} octets fournis, {expected} attendus",
                data.len()
            ));
        }
        let gpu = Arc::clone(&self.gpu);
        let dev = &gpu.device;
        // SAFETY: propriétés de format du GPU courant.
        let feats = unsafe {
            gpu.instance
                .get_physical_device_format_properties(gpu.physical_device, format)
        }
        .optimal_tiling_features;
        if !feats.contains(
            vk::FormatFeatureFlags::SAMPLED_IMAGE
                | vk::FormatFeatureFlags::TRANSFER_DST
                | vk::FormatFeatureFlags::TRANSFER_SRC,
        ) {
            return Err(format!("format {format:?} non échantillonnable sur ce GPU"));
        }
        let storage_capable = feats.contains(vk::FormatFeatureFlags::STORAGE_IMAGE);
        let mut usage = vk::ImageUsageFlags::TRANSFER_DST
            | vk::ImageUsageFlags::TRANSFER_SRC
            | vk::ImageUsageFlags::SAMPLED;
        if storage_capable {
            usage |= vk::ImageUsageFlags::STORAGE;
        }
        let (image_type, extent, layers) = match dim {
            NativeImageDim::D2 => (vk::ImageType::TYPE_2D, (width, height, 1), 1),
            NativeImageDim::D2Array => (vk::ImageType::TYPE_2D, (width, height, 1), depth),
            NativeImageDim::D3 => (vk::ImageType::TYPE_3D, (width, height, depth), 1),
        };
        let info = vk::ImageCreateInfo::default()
            .image_type(image_type)
            .format(format)
            .extent(vk::Extent3D {
                width: extent.0,
                height: extent.1,
                depth: extent.2,
            })
            .mip_levels(1)
            .array_layers(layers)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        // SAFETY: création de l'image et de sa mémoire (DEVICE_LOCAL de préférence).
        let (image, memory) = unsafe {
            let image = dev.create_image(&info, None).map_err(|e| e.to_string())?;
            let reqs = dev.get_image_memory_requirements(image);
            let ty = gpu
                .find_memory_type(reqs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
                .or_else(|| {
                    gpu.find_memory_type(reqs.memory_type_bits, vk::MemoryPropertyFlags::empty())
                });
            let Some(ty) = ty else {
                dev.destroy_image(image, None);
                return Err("aucun type mémoire pour l'image".into());
            };
            let memory = match dev.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(reqs.size)
                    .memory_type_index(ty),
                None,
            ) {
                Ok(m) => m,
                Err(e) => {
                    dev.destroy_image(image, None);
                    return Err(e.to_string());
                }
            };
            if let Err(e) = dev.bind_image_memory(image, memory, 0) {
                dev.destroy_image(image, None);
                dev.free_memory(memory, None);
                return Err(e.to_string());
            }
            (image, memory)
        };
        let id = self.native_images.len();
        self.native_images.push(Some(NativeImage {
            gpu,
            width,
            height,
            depth,
            dim,
            format,
            image,
            memory,
            texel_bytes,
            layout: vk::ImageLayout::UNDEFINED,
            storage_capable,
        }));
        if let Err(e) = self.update_native_image(id, data) {
            self.native_images[id] = None;
            return Err(e);
        }
        sb_debug!(
            "renderer",
            "image native #{id} créée ({width}x{height}x{depth} {dim:?} {format:?}, stockage={storage_capable})"
        );
        Ok(id)
    }

    /// Crée une image native 2D vide en VRAM (destinée à recevoir un `vkCmdCopyImage` GPU→GPU).
    pub(crate) fn create_empty_native_image_2d(
        &mut self,
        width: u32,
        height: u32,
        format: vk::Format,
    ) -> Result<usize, GpuError> {
        let texel_bytes = native_format_texel_bytes(format).unwrap_or(4);
        let gpu = Arc::clone(&self.gpu);
        let dev = &gpu.device;
        let img_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width: width.max(1),
                height: height.max(1),
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(
                vk::ImageUsageFlags::SAMPLED
                    | vk::ImageUsageFlags::TRANSFER_DST
                    | vk::ImageUsageFlags::TRANSFER_SRC,
            )
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        // SAFETY: création d'une image 2D GPU-local pour snapshot RT->SRV.
        let (image, memory) = unsafe {
            let image = dev.create_image(&img_info, None)?;
            let reqs = dev.get_image_memory_requirements(image);
            let ty = gpu
                .find_memory_type(reqs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
                .or_else(|| {
                    gpu.find_memory_type(reqs.memory_type_bits, vk::MemoryPropertyFlags::empty())
                })
                .ok_or(GpuError::Vk(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY))?;
            let memory = match dev.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(reqs.size)
                    .memory_type_index(ty),
                None,
            ) {
                Ok(m) => m,
                Err(e) => {
                    dev.destroy_image(image, None);
                    return Err(e.into());
                }
            };
            if let Err(e) = dev.bind_image_memory(image, memory, 0) {
                dev.destroy_image(image, None);
                dev.free_memory(memory, None);
                return Err(e.into());
            }
            (image, memory)
        };
        let id = self.native_images.len();
        self.native_images.push(Some(NativeImage {
            gpu,
            width: width.max(1),
            height: height.max(1),
            depth: 1,
            dim: NativeImageDim::D2,
            format,
            image,
            memory,
            texel_bytes,
            layout: vk::ImageLayout::UNDEFINED,
            storage_capable: false,
        }));
        Ok(id)
    }

    /// Remplace le contenu d'une image native (mêmes dimensions / format).
    pub fn update_native_image(&mut self, id: usize, data: &[u8]) -> Result<(), String> {
        let Some(Some(img)) = self.native_images.get(id) else {
            return Err(format!("image native #{id} inconnue"));
        };
        let expected = img.byte_len();
        if data.len() != expected {
            return Err(format!(
                "données d'image : {} octets fournis, {expected} attendus",
                data.len()
            ));
        }
        let (image, w, h, old_layout) = (img.image, img.width, img.height, img.layout);
        let (layers, slices) = if img.dim == NativeImageDim::D3 {
            (1, img.depth)
        } else {
            (img.layers(), 1)
        };
        let (staging, staging_mem) = create_host_buffer_raw(
            &self.gpu,
            data.len() as u64,
            vk::BufferUsageFlags::TRANSFER_SRC,
            Some(data),
        )
        .map_err(|e| e.to_string())?;
        let dev = &self.gpu.device;
        let range = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(layers);
        // SAFETY: soumission synchrone staging -> image ; barrières de layout explicites.
        let res = unsafe {
            (|| -> Result<(), vk::Result> {
                dev.reset_fences(&[self.fence])?;
                dev.reset_command_buffer(self.cmd_buf, vk::CommandBufferResetFlags::empty())?;
                dev.begin_command_buffer(
                    self.cmd_buf,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )?;
                let to_dst = vk::ImageMemoryBarrier::default()
                    .old_layout(old_layout)
                    .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .image(image)
                    .subresource_range(range)
                    .src_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE);
                dev.cmd_pipeline_barrier(
                    self.cmd_buf,
                    vk::PipelineStageFlags::ALL_COMMANDS,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_dst],
                );
                let region = [vk::BufferImageCopy::default()
                    .image_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: layers,
                    })
                    .image_extent(vk::Extent3D {
                        width: w,
                        height: h,
                        depth: slices,
                    })];
                dev.cmd_copy_buffer_to_image(
                    self.cmd_buf,
                    staging,
                    image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &region,
                );
                let to_read = vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                    .image(image)
                    .subresource_range(range)
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::SHADER_READ);
                dev.cmd_pipeline_barrier(
                    self.cmd_buf,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::FRAGMENT_SHADER
                        | vk::PipelineStageFlags::VERTEX_SHADER
                        | vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_read],
                );
                dev.end_command_buffer(self.cmd_buf)?;
                let cmds = [self.cmd_buf];
                let submit = [vk::SubmitInfo::default().command_buffers(&cmds)];
                dev.queue_submit(self.gpu.graphics_queue, &submit, self.fence)?;
                dev.wait_for_fences(&[self.fence], true, u64::MAX)
            })()
        };
        // SAFETY: le GPU a terminé (ou la soumission a échoué) : le staging n'est plus utilisé.
        unsafe {
            dev.destroy_buffer(staging, None);
            dev.free_memory(staging_mem, None);
        }
        res.map_err(|e| e.to_string())?;
        if let Some(Some(img)) = self.native_images.get_mut(id) {
            img.layout = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
        }
        Ok(())
    }

    /// Dimensions et format d'une image native.
    pub fn native_image_info(&self, id: usize) -> Option<(u32, u32, vk::Format)> {
        self.native_images
            .get(id)
            .and_then(|i| i.as_ref())
            .map(|i| (i.width, i.height, i.format))
    }

    // ------------------------------------------------------------ pipelines

    fn native_set_layout(
        &self,
        stages: &[&NativeStageInfo],
    ) -> Result<vk::DescriptorSetLayout, String> {
        let mut map: BTreeMap<u32, (vk::DescriptorType, vk::ShaderStageFlags)> = BTreeMap::new();
        for st in stages {
            for b in &st.bindings {
                let ty = descriptor_type(b.kind)?;
                let e = map
                    .entry(b.binding)
                    .or_insert((ty, vk::ShaderStageFlags::empty()));
                if e.0 != ty {
                    return Err(format!(
                        "liaison {} utilisée avec deux types de descripteurs",
                        b.binding
                    ));
                }
                e.1 |= stage_flags(st.stage);
            }
        }
        let binds: Vec<vk::DescriptorSetLayoutBinding> = map
            .iter()
            .map(|(&binding, &(ty, flags))| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(binding)
                    .descriptor_type(ty)
                    .descriptor_count(1)
                    .stage_flags(flags)
            })
            .collect();
        // SAFETY: création du layout de set depuis des liaisons valides.
        unsafe {
            self.gpu.device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&binds),
                None,
            )
        }
        .map_err(|e| format!("vkCreateDescriptorSetLayout: {e}"))
    }

    /// Compile un pipeline graphique natif (VS + PS au format `SBR2`). Aucun attribut de sommet :
    /// le VS lit ses sommets par V# (`buffer_load`). Renvoie l'identifiant de pipeline graphique
    /// (même espace d'identifiants que les pipelines DXBC).
    pub fn create_native_graphics_pipeline(
        &mut self,
        vs_blob: &[u8],
        ps_blob: &[u8],
        cfg: &GraphicsPipelineConfig,
    ) -> Result<usize, String> {
        let (vs_info, vs_spv, vs_exec) =
            load_stage(vs_blob, NativeStage::Vertex).map_err(|e| format!("VS natif : {e}"))?;
        let (ps_info, ps_spv, ps_exec) =
            load_stage(ps_blob, NativeStage::Pixel).map_err(|e| format!("PS natif : {e}"))?;
        if vs_exec || ps_exec {
            sb_debug!(
                "renderer",
                "pipeline natif : un étage graphique modifie EXEC ; la taille de sous-groupe est choisie par le pilote (hypothèse : égale à la taille de vague)"
            );
        }
        for (name, st) in [("VS", &vs_info), ("PS", &ps_info)] {
            if let Some(b) = st.bindings.iter().find(|b| b.kind == "storage_image") {
                return Err(format!(
                    "{name} natif : image de stockage (liaison {}) non supportée dans un étage graphique (transition GENERAL impossible dans une passe de rendu) ; supportée en compute",
                    b.binding
                ));
            }
        }
        let set_layout = self.native_set_layout(&[&vs_info, &ps_info])?;
        let info = NativePipelineInfo {
            gpu: Arc::clone(&self.gpu),
            set_layout,
            rect: Some(RectSource {
                vs_spv: vs_spv.clone(),
                ps_spv: ps_spv.clone(),
                cfg: cfg.clone(),
            }),
            stages: vec![vs_info, ps_info],
        };
        let dev = &self.gpu.device;
        let set_layouts = [set_layout];
        // SAFETY: création du layout de pipeline, des modules et du pipeline ; tout est détruit
        // en cas d'erreur, les modules après création du pipeline.
        unsafe {
            let layout = dev
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts),
                    None,
                )
                .map_err(|e| format!("vkCreatePipelineLayout: {e}"))?;
            let vs_mod = dev
                .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&vs_spv), None)
                .map_err(|e| format!("vkCreateShaderModule(VS natif): {e}"))?;
            let ps_mod = match dev
                .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&ps_spv), None)
            {
                Ok(m) => m,
                Err(e) => {
                    dev.destroy_shader_module(vs_mod, None);
                    dev.destroy_pipeline_layout(layout, None);
                    return Err(format!("vkCreateShaderModule(PS natif): {e}"));
                }
            };
            let stages = [
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::VERTEX)
                    .module(vs_mod)
                    .name(c"main"),
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::FRAGMENT)
                    .module(ps_mod)
                    .name(c"main"),
            ];
            let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
            let res = self.create_gfx_pipeline_raw(&stages, &vertex_input, layout, cfg);
            dev.destroy_shader_module(vs_mod, None);
            dev.destroy_shader_module(ps_mod, None);
            let pipeline = match res {
                Ok(p) => p,
                Err(e) => {
                    dev.destroy_pipeline_layout(layout, None);
                    return Err(e);
                }
            };
            let id = self.pipelines.len();
            self.pipelines.push(Some(GraphicsPipeline {
                gpu: Arc::clone(&self.gpu),
                layout,
                pipeline,
            }));
            self.native_gfx.insert(id, info);
            if id == 0 || id.is_multiple_of(250) {
                sb_info!(
                    "renderer",
                    "VkPipeline graphique natif RDNA 2 #{id} compilé sur '{}'",
                    self.gpu.caps.device_name
                );
            } else {
                sb_debug!(
                    "renderer",
                    "VkPipeline graphique natif RDNA 2 #{id} compilé sur '{}'",
                    self.gpu.caps.device_name
                );
            }
            Ok(id)
        }
    }

    /// Compile un pipeline compute natif (CS au format `SBR2`). Si le programme modifie EXEC,
    /// la taille de sous-groupe est imposée à la taille de vague (`subgroupSizeControl`) ; sans
    /// cette capacité le pipeline est refusé plutôt que de produire des résultats faux.
    pub fn create_native_compute_pipeline(&mut self, cs_blob: &[u8]) -> Result<usize, String> {
        let (cs_info, cs_spv, uses_exec) =
            load_stage(cs_blob, NativeStage::Compute).map_err(|e| format!("CS natif : {e}"))?;
        let wave = cs_info.meta.wave;
        let caps = &self.gpu.caps;
        let force_wave = if uses_exec {
            let ok = caps.has_subgroup_size_control
                && wave >= caps.min_subgroup_size
                && wave <= caps.max_subgroup_size
                && caps
                    .required_subgroup_size_stages
                    .contains(vk::ShaderStageFlags::COMPUTE);
            if !ok {
                return Err(format!(
                    "le programme dépend de la taille de vague ({wave}) mais le GPU ne permet pas de l'imposer"
                ));
            }
            true
        } else {
            false
        };
        let set_layout = self.native_set_layout(&[&cs_info])?;
        let info = NativePipelineInfo {
            gpu: Arc::clone(&self.gpu),
            set_layout,
            rect: None,
            stages: vec![cs_info],
        };
        let dev = &self.gpu.device;
        let set_layouts = [set_layout];
        // SAFETY: création du layout, du module et du pipeline compute.
        unsafe {
            let layout = dev
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts),
                    None,
                )
                .map_err(|e| format!("vkCreatePipelineLayout(CS natif): {e}"))?;
            let module = match dev
                .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&cs_spv), None)
            {
                Ok(m) => m,
                Err(e) => {
                    dev.destroy_pipeline_layout(layout, None);
                    return Err(format!("vkCreateShaderModule(CS natif): {e}"));
                }
            };
            let mut rss = vk::PipelineShaderStageRequiredSubgroupSizeCreateInfo::default()
                .required_subgroup_size(wave);
            let mut stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(module)
                .name(c"main");
            if force_wave {
                stage = stage.push_next(&mut rss);
            }
            let ci = [vk::ComputePipelineCreateInfo::default()
                .stage(stage)
                .layout(layout)];
            let res = dev.create_compute_pipelines(self.pipeline_cache, &ci, None);
            dev.destroy_shader_module(module, None);
            let pipeline = match res {
                Ok(l) => l[0],
                Err((_, e)) => {
                    dev.destroy_pipeline_layout(layout, None);
                    return Err(format!("vkCreateComputePipelines(natif): {e}"));
                }
            };
            let id = self.compute_pipelines.len();
            self.compute_pipelines.push(Some(ComputePipeline {
                gpu: Arc::clone(&self.gpu),
                layout,
                pipeline,
            }));
            self.native_cs.insert(id, info);
            let sub = if force_wave {
                ", sous-groupe imposé"
            } else {
                ""
            };
            if id == 0 || id.is_multiple_of(50) {
                sb_info!(
                    "renderer",
                    "VkPipeline compute natif RDNA 2 #{id} compilé sur '{}' (wave{wave}{sub})",
                    self.gpu.caps.device_name,
                );
            } else {
                sb_debug!(
                    "renderer",
                    "VkPipeline compute natif RDNA 2 #{id} compilé sur '{}' (wave{wave}{sub})",
                    self.gpu.caps.device_name,
                );
            }
            Ok(id)
        }
    }

    /// `true` si le pipeline graphique `id` est natif.
    pub fn is_native_graphics_pipeline(&self, id: usize) -> bool {
        self.native_gfx.contains_key(&id)
    }

    // ------------------------------------------------------------ liaison des ressources

    fn ensure_native_pool(&mut self) -> Result<vk::DescriptorPool, String> {
        if let Some(p) = self.native_pool {
            return Ok(p);
        }
        let sizes = [
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::STORAGE_BUFFER,
                descriptor_count: 8192,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::SAMPLED_IMAGE,
                descriptor_count: 2048,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::STORAGE_IMAGE,
                descriptor_count: 1024,
            },
            vk::DescriptorPoolSize {
                ty: vk::DescriptorType::SAMPLER,
                descriptor_count: 2048,
            },
        ];
        // SAFETY: création du pool de sets natifs (réinitialisé après chaque exécution).
        let pool = unsafe {
            self.gpu.device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1024)
                    .pool_sizes(&sizes),
                None,
            )
        }
        .map_err(|e| format!("vkCreateDescriptorPool(natif): {e}"))?;
        self.native_pool = Some(pool);
        Ok(pool)
    }

    /// Alloue le set d'une commande et y écrit user data + ressources. Les objets temporaires
    /// créés sont consignés dans `temp` (libérés par `native_release`, même en cas d'erreur).
    fn native_bind_resources(
        &self,
        pool: vk::DescriptorPool,
        info: &NativePipelineInfo,
        states: &[&NativeStageState],
        temp: &mut NativeTemp,
    ) -> Result<vk::DescriptorSet, String> {
        let dev = &self.gpu.device;
        let layouts = [info.set_layout];
        // SAFETY: allocation d'un set depuis le pool natif.
        let set = unsafe {
            dev.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(pool)
                    .set_layouts(&layouts),
            )
        }
        .map_err(|e| format!("vkAllocateDescriptorSets(natif): {e}"))?[0];

        let make_buffer = |bytes: &[u8], temp: &mut NativeTemp| -> Result<vk::Buffer, String> {
            let padded = bytes.len().div_ceil(16).max(1) * 16;
            let mut data = vec![0u8; padded];
            data[..bytes.len()].copy_from_slice(bytes);
            let (buf, mem) = create_host_buffer_raw(
                &self.gpu,
                padded as u64,
                vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC,
                Some(&data),
            )
            .map_err(|e| e.to_string())?;
            temp.buffers.push((buf, mem));
            Ok(buf)
        };

        enum Item {
            Buf(u32, usize),
            Img(u32, usize),
            Sto(u32, usize),
            Smp(u32, usize),
        }
        // Images liées en stockage : GENERAL pendant la commande (aussi pour un accès échantillonné
        // à la même image).
        for (si, st) in info.stages.iter().enumerate() {
            let Some(state) = states.get(si) else {
                continue;
            };
            for b in &st.bindings {
                if let (Some(r), "storage_image") = (b.resource, b.kind)
                    && let Some(NativeBinding::Image { image_id, .. }) = state.bindings.get(r)
                    && !temp.storage_images.contains(&(r, *image_id))
                {
                    temp.storage_images.push((r, *image_id));
                }
            }
        }
        let mut items = Vec::new();
        let mut buf_infos: Vec<vk::DescriptorBufferInfo> = Vec::new();
        let mut img_infos: Vec<vk::DescriptorImageInfo> = Vec::new();
        let mut user_done = false;

        for (si, st) in info.stages.iter().enumerate() {
            let state = states
                .get(si)
                .ok_or_else(|| "état d'étage manquant".to_string())?;
            for b in &st.bindings {
                match b.resource {
                    None if b.kind == "sampler" => {
                        let desc = st
                            .inline_samplers
                            .iter()
                            .find(|(bind, _)| *bind == b.binding)
                            .map(|(_, d)| *d)
                            .unwrap_or_default();
                        let smp = self.native_sampler(&desc, temp)?;
                        img_infos.push(vk::DescriptorImageInfo::default().sampler(smp));
                        items.push(Item::Smp(b.binding, img_infos.len() - 1));
                    }
                    None => {
                        debug_assert_eq!(b.binding, USER_DATA_BINDING);
                        if user_done {
                            continue;
                        }
                        // Le user data est commun aux étages : cohérence des préfixes, puis le
                        // plus long sert de contenu (chaque étage lit ses N premiers mots).
                        let longest = states
                            .iter()
                            .max_by_key(|s| s.user_data.len())
                            .copied()
                            .unwrap_or(state);
                        for other in states {
                            let n = longest.user_data.len().min(other.user_data.len());
                            if longest.user_data[..n] != other.user_data[..n] {
                                return Err("user data différent entre étages".into());
                            }
                        }
                        let mut words = vec![0u32; 97];
                        for (idx, &w) in longest.user_data.iter().take(32).enumerate() {
                            words[idx] = w;
                        }
                        for (s_idx, stage_info) in info.stages.iter().enumerate() {
                            if let Some(st_state) = states.get(s_idx) {
                                for sb in &stage_info.bindings {
                                    if let Some(r_idx) = sb.resource
                                        && let Some(&stride) = st_state.buffer_strides.get(r_idx)
                                        && stride != 0
                                        && let Some(slot) = words.get_mut(32 + sb.binding as usize)
                                    {
                                        *slot = stride;
                                    }
                                }
                            }
                        }
                        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
                        let buf = make_buffer(&bytes, temp)?;
                        buf_infos.push(
                            vk::DescriptorBufferInfo::default()
                                .buffer(buf)
                                .range(vk::WHOLE_SIZE),
                        );
                        items.push(Item::Buf(b.binding, buf_infos.len() - 1));
                        user_done = true;
                    }
                    Some(r) => {
                        let bind = state.bindings.get(r).unwrap_or(&NativeBinding::Unbound);
                        match (b.kind, bind) {
                            ("storage_buffer", NativeBinding::Buffer(bytes)) => {
                                let buf = make_buffer(bytes, temp)?;
                                let mem = temp.buffers.last().map(|x| x.1).unwrap_or_default();
                                temp.readbacks.push((r, mem, bytes.len()));
                                buf_infos.push(
                                    vk::DescriptorBufferInfo::default()
                                        .buffer(buf)
                                        .range(vk::WHOLE_SIZE),
                                );
                                items.push(Item::Buf(b.binding, buf_infos.len() - 1));
                            }
                            ("storage_buffer", _) => {
                                static LOGGED_V: std::sync::atomic::AtomicU32 =
                                    std::sync::atomic::AtomicU32::new(0);
                                if LOGGED_V.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 3 {
                                    sb_warn!(
                                        "renderer",
                                        "ressource {r} (V#) non résolue : tampon de zéros lié"
                                    );
                                } else {
                                    sb_debug!(
                                        "renderer",
                                        "ressource {r} (V#) non résolue : tampon de zéros lié"
                                    );
                                }
                                let buf = make_buffer(&[0u8; 16], temp)?;
                                buf_infos.push(
                                    vk::DescriptorBufferInfo::default()
                                        .buffer(buf)
                                        .range(vk::WHOLE_SIZE),
                                );
                                items.push(Item::Buf(b.binding, buf_infos.len() - 1));
                            }
                            ("sampled_image", NativeBinding::Image { image_id, swizzle }) => {
                                let Some(Some(img)) = self.native_images.get(*image_id) else {
                                    return Err(format!("image native #{image_id} inconnue"));
                                };
                                let view = self.native_view(img, *swizzle, temp)?;
                                let layout = if temp.storage_images.iter().any(|x| x.1 == *image_id)
                                {
                                    vk::ImageLayout::GENERAL
                                } else {
                                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
                                };
                                img_infos.push(
                                    vk::DescriptorImageInfo::default()
                                        .image_view(view)
                                        .image_layout(layout),
                                );
                                items.push(Item::Img(b.binding, img_infos.len() - 1));
                            }
                            ("storage_image", NativeBinding::Image { image_id, .. }) => {
                                let Some(Some(img)) = self.native_images.get(*image_id) else {
                                    return Err(format!("image native #{image_id} inconnue"));
                                };
                                if !img.storage_capable {
                                    return Err(format!(
                                        "ressource {r} : le format {:?} ne permet pas l'usage image de stockage sur ce GPU",
                                        img.format
                                    ));
                                }
                                let id_sw = [
                                    vk::ComponentSwizzle::IDENTITY,
                                    vk::ComponentSwizzle::IDENTITY,
                                    vk::ComponentSwizzle::IDENTITY,
                                    vk::ComponentSwizzle::IDENTITY,
                                ];
                                let view = self.native_view(img, id_sw, temp)?;
                                img_infos.push(
                                    vk::DescriptorImageInfo::default()
                                        .image_view(view)
                                        .image_layout(vk::ImageLayout::GENERAL),
                                );
                                items.push(Item::Sto(b.binding, img_infos.len() - 1));
                            }
                            ("storage_image", _) => {
                                static LOGGED: std::sync::atomic::AtomicU32 =
                                    std::sync::atomic::AtomicU32::new(0);
                                if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 3 {
                                    sb_warn!(
                                        "renderer",
                                        "ressource {r} : image de stockage non résolue (T# illisible) ; image de repli liée"
                                    );
                                }
                                let Some(id) = self.native_fallback_storage else {
                                    return Err(format!(
                                        "ressource {r} : image de stockage non résolue (T# illisible) et aucune image de repli"
                                    ));
                                };
                                let Some(Some(img)) = self.native_images.get(id) else {
                                    return Err("image de repli de stockage absente".into());
                                };
                                let id_sw = [
                                    vk::ComponentSwizzle::IDENTITY,
                                    vk::ComponentSwizzle::IDENTITY,
                                    vk::ComponentSwizzle::IDENTITY,
                                    vk::ComponentSwizzle::IDENTITY,
                                ];
                                let view = self.native_view(img, id_sw, temp)?;
                                img_infos.push(
                                    vk::DescriptorImageInfo::default()
                                        .image_view(view)
                                        .image_layout(vk::ImageLayout::GENERAL),
                                );
                                items.push(Item::Sto(b.binding, img_infos.len() - 1));
                            }
                            ("sampled_image", _) => {
                                static LOGGED_UNRES_T: std::sync::atomic::AtomicU32 =
                                    std::sync::atomic::AtomicU32::new(0);
                                if LOGGED_UNRES_T.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                    < 3
                                {
                                    sb_warn!(
                                        "renderer",
                                        "ressource {r} (T#) non résolue : texture blanche liée"
                                    );
                                } else {
                                    sb_debug!(
                                        "renderer",
                                        "ressource {r} (T#) non résolue : texture blanche liée"
                                    );
                                }
                                let view = self
                                    .textures
                                    .first()
                                    .and_then(|t| t.as_ref())
                                    .map(|t| t.view)
                                    .ok_or_else(|| "texture de repli absente".to_string())?;
                                img_infos.push(
                                    vk::DescriptorImageInfo::default()
                                        .image_view(view)
                                        .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL),
                                );
                                items.push(Item::Img(b.binding, img_infos.len() - 1));
                            }
                            ("sampler", other) => {
                                let desc = match other {
                                    NativeBinding::Sampler(d) => *d,
                                    _ => {
                                        sb_warn!(
                                            "renderer",
                                            "ressource {r} (S#) non résolue : échantillonneur par défaut"
                                        );
                                        NativeSamplerDesc::default()
                                    }
                                };
                                let smp = self.native_sampler(&desc, temp)?;
                                img_infos.push(vk::DescriptorImageInfo::default().sampler(smp));
                                items.push(Item::Smp(b.binding, img_infos.len() - 1));
                            }
                            (k, _) => return Err(format!("type de liaison `{k}` non supporté")),
                        }
                    }
                }
            }
        }
        let writes: Vec<vk::WriteDescriptorSet> = items
            .iter()
            .map(|it| match *it {
                Item::Buf(binding, i) => vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(binding)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(std::slice::from_ref(&buf_infos[i])),
                Item::Img(binding, i) => vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(binding)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .image_info(std::slice::from_ref(&img_infos[i])),
                Item::Sto(binding, i) => vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(binding)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .image_info(std::slice::from_ref(&img_infos[i])),
                Item::Smp(binding, i) => vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(binding)
                    .descriptor_type(vk::DescriptorType::SAMPLER)
                    .image_info(std::slice::from_ref(&img_infos[i])),
            })
            .collect();
        // SAFETY: `writes` référence `buf_infos` / `img_infos`, vivants jusqu'ici.
        unsafe { dev.update_descriptor_sets(&writes, &[]) };
        Ok(set)
    }

    fn native_view(
        &self,
        img: &NativeImage,
        swizzle: [vk::ComponentSwizzle; 4],
        temp: &mut NativeTemp,
    ) -> Result<vk::ImageView, String> {
        let info = vk::ImageViewCreateInfo::default()
            .image(img.image)
            .view_type(match img.dim {
                NativeImageDim::D2 => vk::ImageViewType::TYPE_2D,
                NativeImageDim::D2Array => vk::ImageViewType::TYPE_2D_ARRAY,
                NativeImageDim::D3 => vk::ImageViewType::TYPE_3D,
            })
            .format(img.format)
            .components(vk::ComponentMapping {
                r: swizzle[0],
                g: swizzle[1],
                b: swizzle[2],
                a: swizzle[3],
            })
            .subresource_range(
                vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .level_count(1)
                    .layer_count(img.layers()),
            );
        // SAFETY: vue sur une image valide.
        let v = unsafe { self.gpu.device.create_image_view(&info, None) }
            .map_err(|e| format!("vkCreateImageView(natif): {e}"))?;
        temp.views.push(v);
        Ok(v)
    }

    fn native_sampler(
        &self,
        d: &NativeSamplerDesc,
        temp: &mut NativeTemp,
    ) -> Result<vk::Sampler, String> {
        let aniso = d.max_anisotropy > 1.0 && self.gpu_has_anisotropy();
        let mut info = vk::SamplerCreateInfo::default()
            .mag_filter(d.mag_filter)
            .min_filter(d.min_filter)
            .mipmap_mode(d.mipmap_mode)
            .address_mode_u(d.address_u)
            .address_mode_v(d.address_v)
            .address_mode_w(d.address_w)
            .mip_lod_bias(d.mip_lod_bias)
            .anisotropy_enable(aniso)
            .max_anisotropy(if aniso { d.max_anisotropy } else { 1.0 })
            .min_lod(d.min_lod)
            .max_lod(d.max_lod)
            .border_color(d.border_color)
            .unnormalized_coordinates(d.unnormalized);
        if let Some(op) = d.compare_op {
            info = info.compare_enable(true).compare_op(op);
        }
        // SAFETY: création d'un échantillonneur (valeurs validées par le pilote).
        let s = unsafe { self.gpu.device.create_sampler(&info, None) }
            .map_err(|e| format!("vkCreateSampler(natif): {e}"))?;
        temp.samplers.push(s);
        Ok(s)
    }

    fn gpu_has_anisotropy(&self) -> bool {
        // SAFETY: lecture des fonctionnalités du GPU courant.
        unsafe {
            self.gpu
                .instance
                .get_physical_device_features(self.gpu.physical_device)
        }
        .sampler_anisotropy
            == vk::TRUE
    }

    /// Libère les objets temporaires d'une commande et réinitialise le pool de sets.
    pub(crate) fn native_release(&self, temp: NativeTemp) {
        let dev = &self.gpu.device;
        // SAFETY: le GPU a terminé l'exécution (fence attendue) ou rien n'a été soumis.
        unsafe {
            for (b, m) in temp.buffers {
                dev.destroy_buffer(b, None);
                dev.free_memory(m, None);
            }
            for v in temp.views {
                dev.destroy_image_view(v, None);
            }
            for s in temp.samplers {
                dev.destroy_sampler(s, None);
            }
            if let Some(p) = self.native_pool {
                let _ = dev.reset_descriptor_pool(p, vk::DescriptorPoolResetFlags::empty());
            }
        }
    }

    /// Clé de variante d'un draw (voir [`variant_key_for`]).
    pub(crate) fn native_variant_key(&self, nd: &NativeDrawCmd) -> Option<NativeVariantKey> {
        let restart = self
            .native_gfx
            .get(&nd.pipeline_id)
            .and_then(|i| i.rect.as_ref())
            .is_some_and(|r| r.cfg.primitive_restart);
        variant_key_for(nd.pipeline_id, nd.topology, nd.rect_list, restart)
    }

    /// Crée (une seule fois par clé) la variante de pipeline d'un draw : autre topologie Vulkan
    /// et/ou RECT_LIST (VS + GS généré + PS en `TRIANGLE_LIST`, culling désactivé). En cas
    /// d'échec, `None` est mémorisé (avertissement unique) et le dessin retombe sur le pipeline de
    /// base (liste de triangles).
    fn ensure_native_variant(&mut self, nd: &NativeDrawCmd) {
        if (33..=64).contains(&nd.topology) && !nd.rect_list {
            static WARNED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                sb_warn!(
                    "renderer",
                    "topologie {} (patch list) : les pipelines natifs n'ont pas d'étages de tessellation, liste de triangles utilisée",
                    nd.topology
                );
            }
        }
        let Some(key) = self.native_variant_key(nd) else {
            return;
        };
        if self.native_variants.contains_key(&key) {
            return;
        }
        let built = self.build_native_variant(&key);
        let what = if key.rect {
            "variante RECT_LIST (shader de géométrie)".to_string()
        } else {
            format!(
                "variante topologie {} (Vulkan {:?})",
                nd.topology,
                vk::PrimitiveTopology::from_raw(key.topology)
            )
        };
        match &built {
            Ok(_) => sb_info!("renderer", "pipeline natif #{} : {what} créée", key.pid),
            Err(e) => sb_warn!(
                "renderer",
                "pipeline natif #{} : {what} impossible ({e}) ; repli sur la liste de triangles",
                key.pid
            ),
        }
        self.native_variants.insert(key, built.ok());
    }

    fn build_native_variant(
        &self,
        key: &NativeVariantKey,
    ) -> Result<NativeVariantPipeline, String> {
        let pid = key.pid;
        let topo = vk::PrimitiveTopology::from_raw(key.topology);
        if (key.rect || topology_needs_geometry_shader(topo)) && !self.gpu.caps.has_geometry_shader
        {
            return Err("le GPU n'offre pas geometryShader".into());
        }
        let info = self.native_gfx.get(&pid).ok_or("pipeline natif inconnu")?;
        let src = info.rect.as_ref().ok_or("sources du pipeline absentes")?;
        let layout = self
            .pipelines
            .get(pid)
            .and_then(|p| p.as_ref())
            .map(|p| p.layout)
            .ok_or("layout de pipeline absent")?;
        let mut cfg = src.cfg.clone();
        cfg.topology = topo;
        cfg.primitive_restart = key.restart;
        let gs_spv = if key.rect {
            let mut params = info.stages[0].vs_params.clone();
            params.sort_unstable();
            params.dedup();
            let varyings: Vec<crate::rect_gs::GsVarying> = params
                .iter()
                .map(|&location| crate::rect_gs::GsVarying {
                    location,
                    flat_uint: false,
                })
                .collect();
            cfg.cull_mode = vk::CullModeFlags::NONE;
            Some(crate::rect_gs::rect_list_geometry_shader(&varyings))
        } else {
            None
        };
        let dev = &self.gpu.device;
        let mk = |code: &[u32], what: &str| {
            // SAFETY: création d'un module depuis du SPIR-V généré/traduit.
            unsafe {
                dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(code), None)
            }
            .map_err(|e| format!("vkCreateShaderModule({what}) : {e}"))
        };
        let mut modules: Vec<vk::ShaderModule> = Vec::new();
        let mut stages: Vec<vk::PipelineShaderStageCreateInfo> = Vec::new();
        let mut result: Result<(), String> = Ok(());
        let mut add = |code: &[u32], what: &str, stage: vk::ShaderStageFlags| {
            if result.is_err() {
                return;
            }
            match mk(code, what) {
                Ok(m) => {
                    modules.push(m);
                    stages.push(
                        vk::PipelineShaderStageCreateInfo::default()
                            .stage(stage)
                            .module(m)
                            .name(c"main"),
                    );
                }
                Err(e) => result = Err(e),
            }
        };
        add(&src.vs_spv, "VS", vk::ShaderStageFlags::VERTEX);
        if let Some(g) = &gs_spv {
            add(g, "GS RECT_LIST", vk::ShaderStageFlags::GEOMETRY);
        }
        add(&src.ps_spv, "PS", vk::ShaderStageFlags::FRAGMENT);
        let pipeline = match result {
            Ok(()) => {
                let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
                self.create_gfx_pipeline_raw(&stages, &vertex_input, layout, &cfg)
            }
            Err(e) => Err(e),
        };
        // SAFETY: modules détruits après la création du pipeline.
        unsafe {
            for m in modules {
                dev.destroy_shader_module(m, None);
            }
        }
        Ok(NativeVariantPipeline {
            gpu: Arc::clone(&self.gpu),
            pipeline: pipeline?,
        })
    }

    /// Prépare les sets d'une série de `NativeDraw` d'un batch (appelé avant l'enregistrement).
    pub(crate) fn native_prepare_draws(
        &mut self,
        commands: &[RenderCommand],
        temp: &mut NativeTemp,
    ) -> Vec<Option<vk::DescriptorSet>> {
        let mut out: Vec<Option<vk::DescriptorSet>> = vec![None; commands.len()];
        if !commands
            .iter()
            .any(|c| matches!(c, RenderCommand::NativeDraw(_)))
        {
            return out;
        }
        let pool = match self.ensure_native_pool() {
            Ok(p) => p,
            Err(e) => {
                sb_warn!("renderer", "{e}");
                return out;
            }
        };
        if let Err(e) = self.ensure_native_fallback_storage() {
            sb_warn!("renderer", "image de repli de stockage : {e}");
        }
        for c in commands {
            if let RenderCommand::NativeDraw(nd) = c {
                self.ensure_native_variant(nd);
            }
        }
        for (i, c) in commands.iter().enumerate() {
            let RenderCommand::NativeDraw(nd) = c else {
                continue;
            };
            let Some(info) = self.native_gfx.get(&nd.pipeline_id) else {
                sb_warn!(
                    "renderer",
                    "NativeDraw : pipeline #{} n'est pas un pipeline natif",
                    nd.pipeline_id
                );
                continue;
            };
            match self.native_bind_resources(pool, info, &[&nd.vs, &nd.ps], temp) {
                Ok(set) => out[i] = Some(set),
                Err(e) => sb_warn!("renderer", "NativeDraw ignoré : {e}"),
            }
        }
        out
    }

    /// Exécute un `Dispatch` natif ; renvoie, par ressource, le contenu des tampons après
    /// exécution (`Some` pour les V#, `None` sinon) pour la recopie sortante.
    pub fn dispatch_native(
        &mut self,
        cmd: &NativeDispatchCmd,
    ) -> Result<Vec<Option<Vec<u8>>>, String> {
        self.dispatch_native_ex(cmd).map(|o| o.buffers)
    }

    /// Comme [`Self::dispatch_native`], et relit en plus le contenu des images liées en
    /// `storage_image` (texels linéaires serrés, même disposition que `create_native_image_dim`).
    ///
    /// Pour chaque image de stockage : transition `SHADER_READ_ONLY -> GENERAL` avant le
    /// dispatch, barrière d'écriture, copie image -> tampon hôte, puis retour en
    /// `SHADER_READ_ONLY_OPTIMAL`.
    pub fn dispatch_native_ex(
        &mut self,
        cmd: &NativeDispatchCmd,
    ) -> Result<NativeDispatchOutput, String> {
        let (Some(Some(cp)), Some(info)) = (
            self.compute_pipelines.get(cmd.pipeline_id),
            self.native_cs.get(&cmd.pipeline_id),
        ) else {
            return Err(format!(
                "pipeline compute natif #{} inconnu",
                cmd.pipeline_id
            ));
        };
        let (pipeline, layout) = (cp.pipeline, cp.layout);
        let n_res = info.stages[0].meta.resources.len();
        let pool = self.ensure_native_pool()?;
        if let Err(e) = self.ensure_native_fallback_storage() {
            sb_warn!("renderer", "image de repli de stockage : {e}");
        }
        let info = &self.native_cs[&cmd.pipeline_id];
        let mut temp = NativeTemp::default();
        let set = match self.native_bind_resources(pool, info, &[&cmd.cs], &mut temp) {
            Ok(s) => s,
            Err(e) => {
                self.native_release(temp);
                return Err(e);
            }
        };
        // Images de stockage uniques : (id, image Vulkan, couches, étendue, layout, tampon relu)
        struct StoGeom {
            id: usize,
            image: vk::Image,
            layers: u32,
            extent: vk::Extent3D,
            old_layout: vk::ImageLayout,
            buf: vk::Buffer,
            mem: vk::DeviceMemory,
            len: usize,
        }
        let mut geoms: Vec<StoGeom> = Vec::new();
        let mut prep_err = None;
        for &(_, id) in &temp.storage_images {
            if geoms.iter().any(|g| g.id == id) {
                continue;
            }
            let Some(Some(img)) = self.native_images.get(id) else {
                continue;
            };
            let len = img.byte_len();
            match create_host_buffer_raw(
                &self.gpu,
                len as u64,
                vk::BufferUsageFlags::TRANSFER_DST,
                None,
            ) {
                Ok((buf, mem)) => {
                    temp.buffers.push((buf, mem));
                    geoms.push(StoGeom {
                        id,
                        image: img.image,
                        layers: img.layers(),
                        extent: vk::Extent3D {
                            width: img.width,
                            height: img.height,
                            depth: if img.dim == NativeImageDim::D3 {
                                img.depth
                            } else {
                                1
                            },
                        },
                        old_layout: img.layout,
                        buf,
                        mem,
                        len,
                    });
                }
                Err(e) => {
                    prep_err = Some(e.to_string());
                    break;
                }
            }
        }
        if let Some(e) = prep_err {
            self.native_release(temp);
            return Err(format!("tampon de relecture d'image : {e}"));
        }
        let dev = &self.gpu.device;
        // SAFETY: soumission synchrone d'un dispatch ; barrières explicites de layout et d'accès.
        let run = unsafe {
            (|| -> Result<(), vk::Result> {
                dev.reset_fences(&[self.fence])?;
                dev.reset_command_buffer(self.cmd_buf, vk::CommandBufferResetFlags::empty())?;
                dev.begin_command_buffer(
                    self.cmd_buf,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )?;
                let range = |layers: u32| {
                    vk::ImageSubresourceRange::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR)
                        .level_count(1)
                        .layer_count(layers)
                };
                if !geoms.is_empty() {
                    let pre: Vec<vk::ImageMemoryBarrier> = geoms
                        .iter()
                        .map(|g| {
                            vk::ImageMemoryBarrier::default()
                                .old_layout(g.old_layout)
                                .new_layout(vk::ImageLayout::GENERAL)
                                .image(g.image)
                                .subresource_range(range(g.layers))
                                .src_access_mask(
                                    vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE,
                                )
                                .dst_access_mask(
                                    vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
                                )
                        })
                        .collect();
                    dev.cmd_pipeline_barrier(
                        self.cmd_buf,
                        vk::PipelineStageFlags::ALL_COMMANDS,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &pre,
                    );
                }
                dev.cmd_bind_pipeline(self.cmd_buf, vk::PipelineBindPoint::COMPUTE, pipeline);
                dev.cmd_bind_descriptor_sets(
                    self.cmd_buf,
                    vk::PipelineBindPoint::COMPUTE,
                    layout,
                    0,
                    &[set],
                    &[],
                );
                dev.cmd_dispatch(self.cmd_buf, cmd.x.max(1), cmd.y.max(1), cmd.z.max(1));
                if !geoms.is_empty() {
                    let mem = [vk::MemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                        .dst_access_mask(vk::AccessFlags::TRANSFER_READ)];
                    dev.cmd_pipeline_barrier(
                        self.cmd_buf,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::DependencyFlags::empty(),
                        &mem,
                        &[],
                        &[],
                    );
                    for g in &geoms {
                        let region = [vk::BufferImageCopy::default()
                            .image_subresource(vk::ImageSubresourceLayers {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                mip_level: 0,
                                base_array_layer: 0,
                                layer_count: g.layers,
                            })
                            .image_extent(g.extent)];
                        dev.cmd_copy_image_to_buffer(
                            self.cmd_buf,
                            g.image,
                            vk::ImageLayout::GENERAL,
                            g.buf,
                            &region,
                        );
                    }
                    let post: Vec<vk::ImageMemoryBarrier> = geoms
                        .iter()
                        .map(|g| {
                            vk::ImageMemoryBarrier::default()
                                .old_layout(vk::ImageLayout::GENERAL)
                                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                                .image(g.image)
                                .subresource_range(range(g.layers))
                                .src_access_mask(
                                    vk::AccessFlags::TRANSFER_READ | vk::AccessFlags::SHADER_WRITE,
                                )
                                .dst_access_mask(vk::AccessFlags::SHADER_READ)
                        })
                        .collect();
                    dev.cmd_pipeline_barrier(
                        self.cmd_buf,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::ALL_COMMANDS,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &post,
                    );
                }
                let barrier = [vk::MemoryBarrier::default()
                    .src_access_mask(
                        vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::TRANSFER_WRITE,
                    )
                    .dst_access_mask(vk::AccessFlags::HOST_READ)];
                dev.cmd_pipeline_barrier(
                    self.cmd_buf,
                    vk::PipelineStageFlags::COMPUTE_SHADER | vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::HOST,
                    vk::DependencyFlags::empty(),
                    &barrier,
                    &[],
                    &[],
                );
                dev.end_command_buffer(self.cmd_buf)?;
                let cmds = [self.cmd_buf];
                let submit = [vk::SubmitInfo::default().command_buffers(&cmds)];
                dev.queue_submit(self.gpu.graphics_queue, &submit, self.fence)?;
                dev.wait_for_fences(&[self.fence], true, u64::MAX)
            })()
        };
        let read_mem = |mem: vk::DeviceMemory, len: usize| -> Option<Vec<u8>> {
            // SAFETY: mémoire host-visible/coherent d'un tampon d'au moins `len` octets.
            unsafe {
                let p = dev
                    .map_memory(mem, 0, len as u64, vk::MemoryMapFlags::empty())
                    .ok()?;
                let mut v = vec![0u8; len];
                ptr::copy_nonoverlapping(p.cast::<u8>(), v.as_mut_ptr(), len);
                dev.unmap_memory(mem);
                Some(v)
            }
        };
        let mut out = NativeDispatchOutput {
            buffers: vec![None; n_res],
            images: vec![None; n_res],
        };
        if run.is_ok() {
            for &(r, mem, len) in &temp.readbacks {
                if let Some(v) = read_mem(mem, len)
                    && r < out.buffers.len()
                {
                    out.buffers[r] = Some(v);
                }
            }
            for &(r, id) in &temp.storage_images {
                if let Some(g) = geoms.iter().find(|g| g.id == id)
                    && r < out.images.len()
                {
                    out.images[r] = read_mem(g.mem, g.len);
                }
            }
        }
        let touched: Vec<usize> = geoms.iter().map(|g| g.id).collect();
        self.native_release(temp);
        if run.is_ok() {
            for id in touched {
                if let Some(Some(img)) = self.native_images.get_mut(id) {
                    img.layout = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
                }
            }
        }
        run.map_err(|e| format!("dispatch natif : {e}"))?;
        sb_debug!(
            "renderer",
            "Dispatch natif ({}, {}, {}) exécuté sur pipeline #{}",
            cmd.x,
            cmd.y,
            cmd.z,
            cmd.pipeline_id
        );
        Ok(out)
    }

    /// Détruit les pipelines natifs et les images natives (appelé par `Drop`).
    pub(crate) fn native_teardown(&mut self) {
        self.native_variants.clear();
        self.native_gfx.clear();
        self.native_cs.clear();
        self.native_images.clear();
        if let Some(p) = self.native_pool.take() {
            // SAFETY: GPU inactif (appelé après `device_wait_idle`).
            unsafe { self.gpu.device.destroy_descriptor_pool(p, None) };
        }
    }
}

/// Tables de pipelines natifs (champs du renderer).
pub(crate) type NativePipelines = HashMap<usize, NativePipelineInfo>;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::rdna2_native::samples;

    fn renderer(w: u32, h: u32) -> Option<VulkanRenderer> {
        let gpu = GpuContext::new(false).ok()?;
        VulkanRenderer::new(gpu, w, h).ok()
    }

    fn f32s(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    fn u32s(v: &[u32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    #[test]
    fn native_compute_affine_with_table_pointer_and_root_constant() {
        let Some(mut r) = renderer(64, 64) else {
            eprintln!("aucun GPU Vulkan : test ignoré");
            return;
        };
        let cs = samples::cs_affine().to_bytes();
        let id = match r.create_native_compute_pipeline(&cs) {
            Ok(id) => id,
            Err(e) => panic!("pipeline compute natif : {e}"),
        };
        let input: Vec<u32> = (0..128).collect();
        // user data : s0:s1 table, s2:s3 CBV, s4 = échelle
        let user = vec![0, 0, 0, 0, 0.5f32.to_bits()];
        let cmd = NativeDispatchCmd {
            pipeline_id: id,
            x: 2,
            y: 1,
            z: 1,
            cs: NativeStageState {
                user_data: user,
                bindings: vec![
                    NativeBinding::Buffer(u32s(&input)),
                    NativeBinding::Buffer(vec![0u8; 512]),
                    NativeBinding::Buffer(f32s(&[3.0, 0.0, 0.0, 0.0])),
                ],
                ..Default::default()
            },
        };
        let out = r.dispatch_native(&cmd).unwrap();
        let out_buf = out[1].as_ref().expect("tampon de sortie relu");
        assert_eq!(out_buf.len(), 512);
        for i in 0..128usize {
            let v = f32::from_le_bytes(out_buf[i * 4..i * 4 + 4].try_into().unwrap());
            assert_eq!(v, i as f32 * 0.5 + 3.0, "out[{i}]");
        }
        // L'entrée n'est pas modifiée.
        assert_eq!(out[0].as_ref().unwrap(), &u32s(&input));
        // Un identifiant inconnu est une erreur, pas un crash.
        let mut bad = cmd.clone();
        bad.pipeline_id = 99;
        assert!(r.dispatch_native(&bad).is_err());
    }

    // ---------------------------------------------------------------- images de stockage

    fn storage_cs(name: &str) -> Vec<u8> {
        use crate::rdna2_native::{NativeResource, NativeResourceKind, NativeResourceLoc};
        let p = crate::rdna2::test_programs::PROGRAMS
            .iter()
            .find(|p| p.name == name)
            .unwrap();
        let mut meta = NativeShaderMeta::new(NativeStage::Compute, 32);
        meta.local_size = [64, 1, 1];
        meta.num_user_sgprs = 2;
        meta.num_input_vgprs = 1;
        meta.sys_sgpr_flags = 1; // WorkgroupId.x -> s2
        meta.resources = vec![NativeResource {
            kind: NativeResourceKind::Image,
            loc: NativeResourceLoc::Table {
                table_sgpr: 0,
                byte_offset: 0,
            },
        }];
        NativeShader {
            meta,
            code: p.words.to_vec(),
        }
        .to_bytes()
    }

    struct StoRun {
        r: VulkanRenderer,
        pid: usize,
        img: usize,
    }

    impl StoRun {
        /// `None` si aucun GPU ou si le GPU n'offre pas ce format en stockage (test ignoré).
        fn new(
            prog: &str,
            fmt: vk::Format,
            dim: NativeImageDim,
            dims: (u32, u32, u32),
            init: &[u8],
        ) -> Option<Self> {
            let mut r = renderer(64, 64)?;
            let pid = r.create_native_compute_pipeline(&storage_cs(prog)).unwrap();
            let img = match r.create_native_image_dim(dims.0, dims.1, dims.2, dim, fmt, init) {
                Ok(i) => i,
                Err(e) => {
                    eprintln!("{fmt:?} non disponible : {e}");
                    return None;
                }
            };
            if !r.native_images[img].as_ref().unwrap().storage_capable {
                eprintln!("{fmt:?} : pas d'usage stockage sur ce GPU : test ignoré");
                return None;
            }
            Some(Self { r, pid, img })
        }

        fn dispatch(&mut self, groups: u32) -> Vec<u8> {
            let cmd = NativeDispatchCmd {
                pipeline_id: self.pid,
                x: groups,
                y: 1,
                z: 1,
                cs: NativeStageState {
                    user_data: vec![0, 0],
                    bindings: vec![NativeBinding::Image {
                        image_id: self.img,
                        swizzle: [vk::ComponentSwizzle::IDENTITY; 4],
                    }],
                    ..Default::default()
                },
            };
            let out = self.r.dispatch_native_ex(&cmd).unwrap();
            out.images[0].clone().expect("image de stockage relue")
        }
    }

    fn f32_at(b: &[u8], i: usize) -> f32 {
        f32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap())
    }

    fn u32_at(b: &[u8], i: usize) -> u32 {
        u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap())
    }

    fn f16_to_f32(h: u16) -> f32 {
        let (s, e, m) = (
            u32::from(h >> 15),
            u32::from((h >> 10) & 31),
            u32::from(h & 1023),
        );
        let v = match e {
            0 => (m as f32) * 2f32.powi(-24),
            31 => f32::INFINITY,
            _ => (1.0 + m as f32 / 1024.0) * 2f32.powi(e as i32 - 15),
        };
        if s == 1 { -v } else { v }
    }

    #[test]
    fn native_storage_image_rgba32f_2d_written_by_compute() {
        let Some(mut t) = StoRun::new(
            "cs_store_2d",
            vk::Format::R32G32B32A32_SFLOAT,
            NativeImageDim::D2,
            (8, 8, 1),
            &vec![0u8; 8 * 8 * 16],
        ) else {
            return;
        };
        let out = t.dispatch(1);
        assert_eq!(out.len(), 8 * 8 * 16);
        for y in 0..8usize {
            for x in 0..8usize {
                let o = (y * 8 + x) * 4;
                let got = [
                    f32_at(&out, o),
                    f32_at(&out, o + 1),
                    f32_at(&out, o + 2),
                    f32_at(&out, o + 3),
                ];
                assert_eq!(got, [x as f32, y as f32, 0.5, 1.0], "({x},{y})");
            }
        }
    }

    #[test]
    fn native_storage_image_rgba16f_rg16f_r32f_rgba8() {
        let img8 = |fmt, bpp: usize| {
            StoRun::new(
                "cs_store_2d",
                fmt,
                NativeImageDim::D2,
                (8, 8, 1),
                &vec![0u8; 64 * bpp],
            )
        };
        if let Some(mut t) = img8(vk::Format::R16G16B16A16_SFLOAT, 8) {
            let out = t.dispatch(1);
            for y in 0..8usize {
                for x in 0..8usize {
                    let h = |c: usize| {
                        let o = ((y * 8 + x) * 4 + c) * 2;
                        f16_to_f32(u16::from_le_bytes([out[o], out[o + 1]]))
                    };
                    assert_eq!([h(0), h(1), h(2), h(3)], [x as f32, y as f32, 0.5, 1.0]);
                }
            }
        }
        if let Some(mut t) = img8(vk::Format::R16G16_SFLOAT, 4) {
            let out = t.dispatch(1);
            for y in 0..8usize {
                for x in 0..8usize {
                    let h = |c: usize| {
                        let o = ((y * 8 + x) * 2 + c) * 2;
                        f16_to_f32(u16::from_le_bytes([out[o], out[o + 1]]))
                    };
                    assert_eq!([h(0), h(1)], [x as f32, y as f32]);
                }
            }
        }
        if let Some(mut t) = img8(vk::Format::R32_SFLOAT, 4) {
            let out = t.dispatch(1);
            for y in 0..8usize {
                for x in 0..8usize {
                    assert_eq!(f32_at(&out, y * 8 + x), x as f32);
                }
            }
        }
        if let Some(mut t) = img8(vk::Format::R8G8B8A8_UNORM, 4) {
            let out = t.dispatch(1);
            for y in 0..8usize {
                for x in 0..8usize {
                    let o = (y * 8 + x) * 4;
                    let want = |v: usize| if v == 0 { 0u8 } else { 255 };
                    assert_eq!(out[o], want(x), "R({x},{y})");
                    assert_eq!(out[o + 1], want(y), "G({x},{y})");
                    assert!(out[o + 2].abs_diff(128) <= 1, "B");
                    assert_eq!(out[o + 3], 255);
                }
            }
        }
    }

    #[test]
    fn native_storage_image_2d_array_and_3d() {
        for (prog, dim) in [
            ("cs_store_2darray", NativeImageDim::D2Array),
            ("cs_store_3d", NativeImageDim::D3),
        ] {
            let Some(mut t) = StoRun::new(
                prog,
                vk::Format::R32G32B32A32_SFLOAT,
                dim,
                (8, 8, 4),
                &vec![0u8; 8 * 8 * 4 * 16],
            ) else {
                return;
            };
            let out = t.dispatch(4);
            assert_eq!(out.len(), 8 * 8 * 4 * 16);
            for z in 0..4usize {
                for y in 0..8usize {
                    for x in 0..8usize {
                        let o = ((z * 8 + y) * 8 + x) * 4;
                        let got = [f32_at(&out, o), f32_at(&out, o + 1), f32_at(&out, o + 2)];
                        assert_eq!(got, [x as f32, y as f32, z as f32], "{prog} ({x},{y},{z})");
                    }
                }
            }
        }
    }

    #[test]
    fn native_storage_image_integer_formats_and_atomics() {
        for fmt in [vk::Format::R32_UINT, vk::Format::R32_SINT] {
            let Some(mut t) = StoRun::new(
                "cs_store_u32_2d",
                fmt,
                NativeImageDim::D2,
                (8, 8, 1),
                &vec![0u8; 64 * 4],
            ) else {
                continue;
            };
            let out = t.dispatch(1);
            for i in 0..64usize {
                assert_eq!(u32_at(&out, i), i as u32, "{fmt:?}[{i}]");
            }
        }
        if let Some(mut t) = StoRun::new(
            "cs_storage_atomic_2d",
            vk::Format::R32_UINT,
            NativeImageDim::D2,
            (8, 8, 1),
            &vec![0u8; 64 * 4],
        ) {
            let out = t.dispatch(3);
            assert_eq!(u32_at(&out, 0), 64 * 3, "atomicAdd sur le texel (0,0)");
            assert!((1..64).all(|i| u32_at(&out, i) == 0));
        }
    }

    #[test]
    fn native_storage_image_read_modify_write_persists_across_dispatches() {
        let init: Vec<u8> = (0..64 * 4).flat_map(|i| (i as f32).to_le_bytes()).collect();
        let Some(mut t) = StoRun::new(
            "cs_storage_rw_2d",
            vk::Format::R32G32B32A32_SFLOAT,
            NativeImageDim::D2,
            (8, 8, 1),
            &init,
        ) else {
            return;
        };
        let out1 = t.dispatch(1);
        for p in 0..64usize {
            assert_eq!(f32_at(&out1, p * 4), (p * 4) as f32 + 1.0, "R[{p}]");
            assert_eq!(f32_at(&out1, p * 4 + 1), (p * 4 + 1) as f32 + 2.0, "G[{p}]");
            assert_eq!(f32_at(&out1, p * 4 + 2), (p * 4 + 2) as f32, "B inchangé");
        }
        // le contenu GPU persiste (layout rétabli en lecture seule) : 2e passe cumulative
        let out2 = t.dispatch(1);
        assert_eq!(f32_at(&out2, 0), 2.0);
        assert_eq!(f32_at(&out2, 1), 5.0); // 1 + 2 + 2
        // un téléversement après un dispatch reste possible
        t.r.update_native_image(t.img, &init).unwrap();
        assert_eq!(f32_at(&t.dispatch(1), 0), 1.0);
    }

    #[test]
    fn storage_image_is_a_descriptor_type() {
        assert_eq!(
            descriptor_type("storage_image").unwrap(),
            vk::DescriptorType::STORAGE_IMAGE
        );
        assert!(descriptor_type("combined").is_err());
    }

    fn textured_draw(r: &mut VulkanRenderer, pid: usize, tint: [f32; 4], img: usize) {
        let verts: [[f32; 8]; 3] = [
            [-1.0, -1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            [3.0, -1.0, 0.0, 1.0, 2.0, 0.0, 0.0, 1.0],
            [-1.0, 3.0, 0.0, 1.0, 0.0, 2.0, 0.0, 1.0],
        ];
        textured_draw_ex(r, pid, tint, img, &verts, false, 0);
    }

    fn textured_draw_ex(
        r: &mut VulkanRenderer,
        pid: usize,
        tint: [f32; 4],
        img: usize,
        verts: &[[f32; 8]],
        rect_list: bool,
        topology: u32,
    ) {
        let vb: Vec<u8> = verts.iter().flat_map(|v| f32s(v)).collect();
        let mut ps_user = vec![0u32; 4];
        ps_user.extend(tint.iter().map(|f| f.to_bits()));
        let id = pid;
        let cmd = NativeDrawCmd {
            pipeline_id: id,
            vertex_count: verts.len() as u32,
            instance_count: 1,
            first_vertex: 0,
            first_instance: 0,
            indexed: None,
            rect_list,
            topology,
            vs: NativeStageState {
                user_data: vec![0, 0],
                bindings: vec![NativeBinding::Buffer(vb)],
                ..Default::default()
            },
            ps: NativeStageState {
                user_data: ps_user,
                bindings: vec![
                    NativeBinding::Image {
                        image_id: img,
                        swizzle: [vk::ComponentSwizzle::IDENTITY; 4],
                    },
                    NativeBinding::Sampler(NativeSamplerDesc::default()),
                ],
                ..Default::default()
            },
        };
        r.execute_commands(&[
            RenderCommand::Clear {
                rgba: [0.0, 0.0, 0.0, 1.0],
            },
            RenderCommand::SetPipeline { pipeline_id: id },
            RenderCommand::NativeDraw(Box::new(cmd)),
        ])
        .unwrap();
    }

    /// RECT_LIST : 3 sommets (coin pivot v0, v1, v2) -> rectangle plein écran (4 coins couverts) ;
    /// le même draw en liste de triangles ne couvre que la moitié (diagonale).
    #[test]
    fn native_rect_list_three_vertices_cover_the_whole_screen() {
        let Some(mut r) = renderer(64, 64) else {
            eprintln!("aucun GPU Vulkan : test ignoré");
            return;
        };
        if !r.gpu.caps.has_geometry_shader {
            eprintln!("geometryShader absent : test ignoré");
            return;
        }
        let pid = r
            .create_native_graphics_pipeline(
                &samples::vs_textured().to_bytes(),
                &samples::ps_tint().to_bytes(),
                &GraphicsPipelineConfig::default(),
            )
            .unwrap();
        let texels: [[u8; 4]; 4] = [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 255, 255],
        ];
        let data: Vec<u8> = texels.iter().flatten().copied().collect();
        let img = r
            .create_native_image(2, 2, vk::Format::R8G8B8A8_UNORM, &data)
            .unwrap();
        // pivot (-1,-1), puis (1,-1) et (-1,1) : le 4e sommet (1,1) est extrapolé
        let verts: [[f32; 8]; 3] = [
            [-1.0, -1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            [1.0, -1.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0],
            [-1.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0],
        ];
        let px = |buf: &[u8], x: usize, y: usize| {
            let i = (y * 64 + x) * 4;
            [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
        };
        textured_draw_ex(&mut r, pid, [1.0; 4], img, &verts, true, 0);
        let buf = r.readback_rgba().unwrap();
        assert_eq!(px(&buf, 2, 61), [255, 0, 0, 255], "bas-gauche");
        assert_eq!(px(&buf, 61, 61), [0, 255, 0, 255], "bas-droite");
        assert_eq!(px(&buf, 2, 2), [0, 0, 255, 255], "haut-gauche");
        assert_eq!(
            px(&buf, 61, 2),
            [255, 255, 255, 255],
            "haut-droite (4e sommet)"
        );
        let covered = buf.chunks(4).filter(|p| p[..3] != [0, 0, 0]).count();
        assert_eq!(covered, 64 * 64, "tous les pixels couverts");
        // Même draw en simple triangle : la moitié seulement (le coin haut-droit reste noir).
        textured_draw_ex(&mut r, pid, [1.0; 4], img, &verts, false, 0);
        let buf = r.readback_rgba().unwrap();
        assert_eq!(
            px(&buf, 61, 2)[..3],
            [0, 0, 0],
            "triangle : coin opposé non rempli"
        );
        assert_eq!(px(&buf, 2, 61), [255, 0, 0, 255]);
    }

    fn topo_setup() -> Option<(VulkanRenderer, usize, usize)> {
        let mut r = renderer(64, 64)?;
        let pid = r
            .create_native_graphics_pipeline(
                &samples::vs_textured().to_bytes(),
                &samples::ps_tint().to_bytes(),
                &GraphicsPipelineConfig::default(),
            )
            .unwrap();
        let texels: [[u8; 4]; 4] = [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 255, 255],
        ];
        let data: Vec<u8> = texels.iter().flatten().copied().collect();
        let img = r
            .create_native_image(2, 2, vk::Format::R8G8B8A8_UNORM, &data)
            .unwrap();
        Some((r, pid, img))
    }

    fn vtx(x: f32, y: f32, u: f32, v: f32) -> [f32; 8] {
        [x, y, 0.0, 1.0, u, v, 0.0, 1.0]
    }

    /// Quad plein écran en TRIANGLESTRIP (4 sommets) et en TRIANGLEFAN : 4 coins couverts.
    #[test]
    fn native_triangle_strip_and_fan_quads_cover_the_whole_screen() {
        let Some((mut r, pid, img)) = topo_setup() else {
            eprintln!("aucun GPU Vulkan : test ignoré");
            return;
        };
        let px = |buf: &[u8], x: usize, y: usize| {
            let i = (y * 64 + x) * 4;
            [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
        };
        let cases: [(&str, u32, [[f32; 8]; 4]); 2] = [
            (
                "strip",
                5,
                [
                    vtx(-1.0, -1.0, 0.0, 0.0),
                    vtx(1.0, -1.0, 1.0, 0.0),
                    vtx(-1.0, 1.0, 0.0, 1.0),
                    vtx(1.0, 1.0, 1.0, 1.0),
                ],
            ),
            (
                "fan",
                6,
                [
                    vtx(-1.0, -1.0, 0.0, 0.0),
                    vtx(1.0, -1.0, 1.0, 0.0),
                    vtx(1.0, 1.0, 1.0, 1.0),
                    vtx(-1.0, 1.0, 0.0, 1.0),
                ],
            ),
        ];
        for (name, topo, verts) in cases {
            textured_draw_ex(&mut r, pid, [1.0; 4], img, &verts, false, topo);
            let buf = r.readback_rgba().unwrap();
            assert_eq!(px(&buf, 2, 61), [255, 0, 0, 255], "{name} bas-gauche");
            assert_eq!(px(&buf, 61, 61), [0, 255, 0, 255], "{name} bas-droite");
            assert_eq!(px(&buf, 2, 2), [0, 0, 255, 255], "{name} haut-gauche");
            assert_eq!(px(&buf, 61, 2), [255, 255, 255, 255], "{name} haut-droite");
            let covered = buf.chunks(4).filter(|p| p[..3] != [0, 0, 0]).count();
            assert_eq!(covered, 64 * 64, "{name} : tous les pixels couverts");
        }
        // Le même quad en liste de triangles (4 sommets) : un seul triangle, coin opposé vide.
        let quad = [
            vtx(-1.0, -1.0, 0.0, 0.0),
            vtx(1.0, -1.0, 1.0, 0.0),
            vtx(-1.0, 1.0, 0.0, 1.0),
            vtx(1.0, 1.0, 1.0, 1.0),
        ];
        textured_draw_ex(&mut r, pid, [1.0; 4], img, &quad, false, 4);
        let buf = r.readback_rgba().unwrap();
        assert_eq!(px(&buf, 61, 2)[..3], [0, 0, 0]);
    }

    /// LINELIST / LINESTRIP / POINTLIST : primitives non triangulaires rastérisées.
    #[test]
    fn native_line_and_point_topologies_rasterize() {
        let Some((mut r, pid, img)) = topo_setup() else {
            eprintln!("aucun GPU Vulkan : test ignoré");
            return;
        };
        let lit = |buf: &[u8]| -> Vec<(usize, usize)> {
            buf.chunks(4)
                .enumerate()
                .filter(|(_, p)| p[..3] != [0, 0, 0])
                .map(|(i, _)| (i % 64, i / 64))
                .collect()
        };
        // ligne horizontale au milieu : y = 0 (pixel ~32), de x = -0.5 à 0.5
        let line = [vtx(-0.5, 0.0, 0.5, 0.5), vtx(0.5, 0.0, 0.5, 0.5)];
        for (name, topo) in [("line list", 2u32), ("line strip", 3)] {
            textured_draw_ex(&mut r, pid, [1.0; 4], img, &line, false, topo);
            let px = lit(&r.readback_rgba().unwrap());
            assert!(px.len() >= 20, "{name} : {} pixels", px.len());
            assert!(
                px.iter()
                    .all(|&(x, y)| (14..=50).contains(&x) && (30..=33).contains(&y)),
                "{name}"
            );
        }
        // un point au centre
        let point = [vtx(0.0, 0.0, 0.5, 0.5)];
        textured_draw_ex(&mut r, pid, [1.0; 4], img, &point, false, 1);
        let px = lit(&r.readback_rgba().unwrap());
        assert!(!px.is_empty(), "point list : aucun pixel");
        assert!(px.len() <= 4, "point list : {} pixels", px.len());
        assert!(
            px.iter()
                .all(|&(x, y)| (30..=34).contains(&x) && (30..=34).contains(&y))
        );
    }

    /// TRIANGLELIST_ADJ (12) : 6 sommets par triangle, seuls les sommets 0, 2, 4 sont rastérisés.
    #[test]
    fn native_triangle_list_with_adjacency_draws_the_primary_vertices() {
        let Some((mut r, pid, img)) = topo_setup() else {
            eprintln!("aucun GPU Vulkan : test ignoré");
            return;
        };
        if !r.gpu.caps.has_geometry_shader {
            return;
        }
        let adj = vtx(0.0, 0.0, 0.0, 0.0);
        let verts = [
            vtx(-1.0, -1.0, 0.0, 0.0),
            adj,
            vtx(3.0, -1.0, 2.0, 0.0),
            adj,
            vtx(-1.0, 3.0, 0.0, 2.0),
            adj,
        ];
        textured_draw_ex(&mut r, pid, [1.0; 4], img, &verts, false, 12);
        let buf = r.readback_rgba().unwrap();
        let covered = buf.chunks(4).filter(|p| p[..3] != [0, 0, 0]).count();
        assert_eq!(covered, 64 * 64, "triangle plein écran via adjacence");
    }

    #[test]
    fn topology_table_and_variant_keys() {
        use vk::PrimitiveTopology as T;
        let want = [
            (0, T::TRIANGLE_LIST),
            (1, T::POINT_LIST),
            (2, T::LINE_LIST),
            (3, T::LINE_STRIP),
            (4, T::TRIANGLE_LIST),
            (5, T::TRIANGLE_STRIP),
            (6, T::TRIANGLE_FAN),
            (10, T::LINE_LIST_WITH_ADJACENCY),
            (11, T::LINE_STRIP_WITH_ADJACENCY),
            (12, T::TRIANGLE_LIST_WITH_ADJACENCY),
            (13, T::TRIANGLE_STRIP_WITH_ADJACENCY),
        ];
        for (d, v) in want {
            assert_eq!(d3d_topology_to_vk(d), Some(v), "{d}");
        }
        for d in [7, 8, 9, 14, 33, 64, 0x11, 0x1234] {
            assert_eq!(d3d_topology_to_vk(d), None, "{d}");
        }
        // la liste de triangles simple n'a pas de variante ; le restart seul n'en crée pas
        assert_eq!(variant_key_for(3, 4, false, false), None);
        assert_eq!(variant_key_for(3, 0, false, true), None);
        assert_eq!(variant_key_for(3, 33, false, true), None, "patch : repli");
        // bandes : variante ; restart seulement pour bandes/éventail
        let k = variant_key_for(3, 5, false, false).unwrap();
        assert_eq!(
            (k.pid, k.topology, k.rect, k.restart),
            (3, T::TRIANGLE_STRIP.as_raw(), false, false)
        );
        assert!(variant_key_for(3, 5, false, true).unwrap().restart);
        assert!(variant_key_for(3, 6, false, true).unwrap().restart);
        assert!(
            !variant_key_for(3, 2, false, true).unwrap().restart,
            "line list : pas de restart"
        );
        assert_ne!(
            variant_key_for(3, 5, false, true),
            variant_key_for(3, 5, false, false)
        );
        assert_ne!(
            variant_key_for(3, 5, false, false),
            variant_key_for(9, 5, false, false)
        );
        // RECT_LIST : entrée TRIANGLE_LIST quelle que soit la topologie, sans restart
        let r1 = variant_key_for(3, 0x11, true, true).unwrap();
        assert_eq!(
            (r1.topology, r1.rect, r1.restart),
            (T::TRIANGLE_LIST.as_raw(), true, false)
        );
        assert_eq!(r1, variant_key_for(3, 5, true, false).unwrap());
        assert!(topology_allows_restart(T::LINE_STRIP) && !topology_allows_restart(T::LINE_LIST));
    }

    /// RECT_LIST : pour chacun des 6 ordres des trois coins (et chaque choix de 3 coins sur 4)
    /// d'un rectangle plein écran, le pivot est détecté par le GS et tout le rectangle est couvert.
    #[test]
    fn native_rect_list_covers_the_rectangle_for_every_corner_order() {
        let Some((mut r, pid, img)) = topo_setup() else {
            eprintln!("aucun GPU Vulkan : test ignoré");
            return;
        };
        if !r.gpu.caps.has_geometry_shader {
            return;
        }
        // coins NDC avec leur uv (bas-gauche rouge, bas-droite vert, haut-gauche bleu, haut-droite blanc)
        let corners = [
            vtx(-1.0, -1.0, 0.0, 0.0),
            vtx(1.0, -1.0, 1.0, 0.0),
            vtx(1.0, 1.0, 1.0, 1.0),
            vtx(-1.0, 1.0, 0.0, 1.0),
        ];
        let px = |buf: &[u8], x: usize, y: usize| {
            let i = (y * 64 + x) * 4;
            [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
        };
        let perms = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        for skip in 0..4usize {
            let triple: Vec<usize> = (0..4).filter(|&c| c != skip).collect();
            for perm in perms {
                let verts = [
                    corners[triple[perm[0]]],
                    corners[triple[perm[1]]],
                    corners[triple[perm[2]]],
                ];
                textured_draw_ex(&mut r, pid, [1.0; 4], img, &verts, true, 0x11);
                let buf = r.readback_rgba().unwrap();
                let covered = buf.chunks(4).filter(|p| p[..3] != [0, 0, 0]).count();
                let tag = format!("coins sans #{skip}, ordre {perm:?}");
                assert_eq!(covered, 64 * 64, "{tag} : rectangle incomplet");
                assert_eq!(px(&buf, 2, 61), [255, 0, 0, 255], "{tag} bas-gauche");
                assert_eq!(px(&buf, 61, 61), [0, 255, 0, 255], "{tag} bas-droite");
                assert_eq!(px(&buf, 2, 2), [0, 0, 255, 255], "{tag} haut-gauche");
                assert_eq!(px(&buf, 61, 2), [255, 255, 255, 255], "{tag} haut-droite");
            }
        }
    }

    #[test]
    fn native_graphics_textured_triangle_with_root_constant_tint() {
        let Some(mut r) = renderer(64, 64) else {
            eprintln!("aucun GPU Vulkan : test ignoré");
            return;
        };
        let pid = match r.create_native_graphics_pipeline(
            &samples::vs_textured().to_bytes(),
            &samples::ps_tint().to_bytes(),
            &GraphicsPipelineConfig::default(),
        ) {
            Ok(id) => id,
            Err(e) => panic!("pipeline graphique natif : {e}"),
        };
        assert!(r.is_native_graphics_pipeline(pid));
        let texels: [[u8; 4]; 4] = [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 255, 255],
        ];
        let data: Vec<u8> = texels.iter().flatten().copied().collect();
        let img = r
            .create_native_image(2, 2, vk::Format::R8G8B8A8_UNORM, &data)
            .unwrap();
        assert!(
            r.create_native_image(2, 2, vk::Format::R8G8B8A8_UNORM, &data[..8])
                .is_err(),
            "taille de données vérifiée"
        );
        let px = |buf: &[u8], x: usize, y: usize| {
            let i = (y * 64 + x) * 4;
            [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
        };
        // Orientation : convention D3D (v croît vers le haut de l'image avec le viewport inversé).
        textured_draw(&mut r, pid, [1.0; 4], img);
        let buf = r.readback_rgba().unwrap();
        assert_eq!(
            px(&buf, 16, 48),
            [255, 0, 0, 255],
            "bas-gauche = texel (0,0)"
        );
        assert_eq!(
            px(&buf, 48, 48),
            [0, 255, 0, 255],
            "bas-droite = texel (1,0)"
        );
        assert_eq!(
            px(&buf, 16, 16),
            [0, 0, 255, 255],
            "haut-gauche = texel (0,1)"
        );
        assert_eq!(
            px(&buf, 48, 16),
            [255, 255, 255, 255],
            "haut-droite = texel (1,1)"
        );
        // Teinte (constantes racine -> user SGPR) : R/2, G/4.
        textured_draw(&mut r, pid, [0.5, 0.25, 1.0, 1.0], img);
        let buf = r.readback_rgba().unwrap();
        let near = |a: [u8; 4], b: [u8; 4]| a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= 1);
        assert!(
            near(px(&buf, 16, 48), [128, 0, 0, 255]),
            "{:?}",
            px(&buf, 16, 48)
        );
        assert!(
            near(px(&buf, 48, 16), [128, 64, 255, 255]),
            "{:?}",
            px(&buf, 48, 16)
        );
        // Mise à jour du contenu de l'image : pris en compte au dessin suivant.
        let green: Vec<u8> = [0u8, 255, 0, 255].repeat(4);
        r.update_native_image(img, &green).unwrap();
        textured_draw(&mut r, pid, [1.0; 4], img);
        let buf = r.readback_rgba().unwrap();
        assert_eq!(px(&buf, 16, 16), [0, 255, 0, 255]);
        // Swizzle du T# (R<-B) appliqué par la vue.
        // (couvert côté HLE ; ici on vérifie seulement que la vue est acceptée)
        assert_eq!(
            r.native_image_info(img),
            Some((2, 2, vk::Format::R8G8B8A8_UNORM))
        );
    }

    #[test]
    fn native_pipeline_rejects_wrong_stage_and_bad_blob() {
        let Some(mut r) = renderer(32, 32) else {
            eprintln!("aucun GPU Vulkan : test ignoré");
            return;
        };
        let cfg = GraphicsPipelineConfig::default();
        let vs = samples::vs_textured().to_bytes();
        let ps = samples::ps_tint().to_bytes();
        assert!(r.create_native_graphics_pipeline(&ps, &vs, &cfg).is_err());
        assert!(
            r.create_native_graphics_pipeline(b"DXBCxxxx", &ps, &cfg)
                .is_err()
        );
        assert!(r.create_native_compute_pipeline(&vs).is_err());
    }
}
