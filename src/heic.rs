//! HEIC/HEIF 手机静图首期解码臂(#241,ADR 0010):
//! 容器复用依赖树内已有的 `oxideav-heif =0.0.13`(`default-features = false`,
//! 纯 standalone 容器层,零编解码器/压缩依赖),HEVC 静图解码使用
//! `heifer-hevc-dec =1.7.0`(纯 Rust 零依赖单叶 crate,不引入
//! `heifer-isobmff` 或顶层 `heifer`),自建纯 Rust YUV→RGB8/RGB16
//! 转换核。
//!
//! 职责边界(与 `avif.rs`/`svg.rs` 同构):本模块只放纯逻辑——
//! 512 B 候选嗅探、有界整文件解析与 `pitm → dimg → ipma` 互斥路由
//! (遇 `av1C` 交回 AVIF 臂)、独立 `hvc1` 与全 `hvc1` `grid` 串行
//! 逐 tile 解码(带取消检查、显式 `max_pixels = 1 << 26`、头信息与
//! 实解码双预算复核)、双轴色彩策略(区分 MIAF 与一般 HEIF、区分
//! YUV 矩阵/range 与 RGB/ICC 色彩处理)、YUV→RGB8/RGB16 转换核、以及
//! 按 `ipma` 关联序执行的 `clap`/`irot`/`imir`(不叠加 EXIF Orientation)。
//!
//! 首期范围:
//! - 支持:独立 `hvc1` 主图、叶子全为 `hvc1` 的 `grid` 主图;带封面主图
//!   的序列文件(如 `C001.heic`)仅显示静态主图、不播放序列。
//! - 后续期:alpha 辅助项(次期)、`iden`(次期)、`iovl`(末期);HDR gain map
//!   (`other_auxiliaries`)绝不误认成 alpha。
//! - 用户级拒绝:纯图像序列(无 `meta`/`pitm`)、主图解码路径上需要 `pred`/
//!   `rref` 的项(如 `C044.heic`)、`hev1`、`tmap`、未知/未实现的 essential
//!   属性、非法或超预算尺寸、以及接受集外的矩阵/HDR transfer/无 ICC 宽色域。

use std::sync::atomic::{AtomicBool, Ordering};

use heifer_hevc_dec::{DecodeOptions, Frame};
use oxideav_heif::boxes::fourcc_str;
use oxideav_heif::gainmap::{GainMapMetadata, transfer_to_linear};
use oxideav_heif::hvcc::{NAL_SPS, split_length_prefixed};
use oxideav_heif::meta::reference;
use oxideav_heif::props::Clap;
use oxideav_heif::{Colr, GridDescriptor, HeifFile, HevcConfig, ImageKind, ImageNode, Property};

const FOURCC_HVC1: [u8; 4] = *b"hvc1";
const FOURCC_HEV1: [u8; 4] = *b"hev1";
const FOURCC_ALTR: [u8; 4] = *b"altr";
const FOURCC_TMAP: [u8; 4] = *b"tmap";

/// 单条 HEIC/HEIF 输入的体积预算(字节),与 SVG/AVIF 臂同值(128 MiB)。
pub(crate) const MAX_INPUT_BYTES: u64 = 128 * 1024 * 1024;

/// 解码侧单帧及累计解码像素上限:2^26 px(67,108,864 px)。
///
/// 与 `loader::MAX_TOTAL_FRAME_BYTES`(512 MiB) 对齐:即使进入
/// `F16Srgb`/`F16P3` 深源(8 B/px),`2^26 × 8 == 512 MiB` 也不越界;
/// 同时显式覆盖 `heifer-hevc-dec` 默认的 `DEFAULT_MAX_PIXELS = 1 << 27`。
pub(crate) const MAX_DECODE_PIXELS: u64 = 1 << 26;

/// `heifer-hevc-dec` 解码选项:显式钉死 `max_pixels = 1 << 26`。
pub(crate) fn decode_options() -> DecodeOptions {
    DecodeOptions::new().with_max_pixels(MAX_DECODE_PIXELS)
}

/// Layer 0(512 B 前缀纯函数):只判断 `ftyp@0` 是否属于 HEIF 族候选,
/// 绝不在 512 B 窗口里寻找 `hvcC`(手机照片的 `hvcC` 常在 2 KB 后,
/// `MIAF001.heic` 在 113 KB 后)。
///
/// 现有 `avif::sniff`(`avif`/`avis`/`avio` brand)优先命中并保持不变;
/// 仅包含中立 brand(如 `mif1`/`miaf`)的文件由此进入 Layer 1 有界解析,
/// 若主图关联到 `av1C`/`av01`,再经 [`HeicOutcome::HandToAvif`] 交回 AVIF 臂。
pub(crate) fn sniff_candidate(head: &[u8]) -> bool {
    oxideav_heif::ftyp::probe_score(head) > 0 && !crate::avif::sniff(head)
}

/// 解码后交由 `loader.rs` 拼装成 `PixelFrame` 的原始 RGB 缓冲。
///
/// - 8-bit 走 `Rgba8`(不透明 A=255,4 B/px),交 `assemble_frame`
///   (无非 sRGB ICC 落 BGRA8 `Srgb`,有 Display P3 等 ICC 经 WCS 进 `F16Srgb`/`F16P3`);
/// - 10/12-bit 走 `Rgb16`(满量程 0..=65535,6 B/px),直交 `assemble_deep_frame`
///   进 `ContentSpace::F16Srgb`/`F16P3` 深源,绝不经 8-bit 中转。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HeicPixels {
    Rgba8(Vec<u8>),
    Rgb16(Vec<u16>),
}

/// 已反归一化到 log₂ 域的 ISO 21496-1 增益平面(停留在增益图自身分辨率,
/// 在合并扫描线中按 §6.2.2 双线性重采样,避免全尺寸 f64 中间缓冲)。
#[derive(Debug)]
pub(crate) enum GainPlane {
    /// 单通道增益(`!is_multichannel`),`width * height` 个 log₂ f32。
    Mono(Vec<f32>),
    /// 三通道增益(`is_multichannel`),`width * height * 3` 个交错 RGB log₂ f32。
    Rgb(Vec<f32>),
}

/// `tmap` 派生项自身携带的 `ipma` 几何变换(按关联序在合成后的 scRGB 缓冲上执行)。
#[derive(Debug, Clone, Copy)]
pub(crate) enum TmapTransform {
    Clap(Clap),
    Irot(u8),
    Imir(u8),
}

/// 与当前主图配对(`altr` + `tmap` + `dimg [primary, gain]`)并已解码完成的
/// ISO 21496-1 增益图载荷(仅在目标显示器存在正 HDR headroom 时解码)。
#[derive(Debug)]
pub(crate) struct HeicGainMap {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) plane: GainPlane,
    pub(crate) metadata: GainMapMetadata,
    /// `tmap` 项自身 `colr(nclx)` 声明的目标原色(仅 `!use_base_colour_space` 时需要)。
    pub(crate) alt_primaries: Option<u16>,
    pub(crate) tmap_transforms: Vec<TmapTransform>,
}

/// 解码产出:几何尺寸(已按 `ipma` 顺序完成 `clap`/`irot`/`imir`,禁止再叠加 EXIF)、
/// 像素缓冲、底图有效 CICP、嵌入 ICC、是否含配对增益图标记、以及可选的已解码增益图。
#[derive(Debug)]
pub(crate) struct HeicImage {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) pixels: HeicPixels,
    pub(crate) base_cicp: Cicp,
    pub(crate) icc: Option<Vec<u8>>,
    /// 即使当前在 SDR/WCG/WARP 下未解码增益平面,只要检测到合法 `altr`/`tmap`
    /// 配对即置 true,供后续显示器 HDR 状态切换时触发重解码。
    pub(crate) has_gain_map: bool,
    pub(crate) gain_map: Option<HeicGainMap>,
}

/// HEIC 解码入口的三种返回态(与 `loader.rs` 的 `Stop` 协议一对一对应)。
#[derive(Debug)]
pub(crate) enum HeicOutcome {
    /// 已解出主图静图。
    Decoded(Box<HeicImage>),
    /// 经 `pitm → dimg → ipma` 核实主图编码为 AV1(`av01`/`av1C`),
    /// 原样复用已读字节交回 AVIF 臂处理。
    HandToAvif,
    /// 解码过程中收到 `terminate` 取消信号。
    Terminated,
}

/// YUV→RGB 轴的矩阵枚举(H.273 Table 4 接受集)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum YuvMatrix {
    /// MC=0:恒等矩阵(平面直读为 G,B,R;仅允许 4:4:4)。
    Identity,
    /// MC=1:BT.709(Kr=0.2126, Kb=0.0722)。
    Bt709,
    /// MC=5(BT.470BG) / MC=6(BT.601 / SMPTE 170M):Kr=0.299, Kb=0.114。
    Bt601,
}

/// Axis 1:YUV→RGB 转换所需参数(与 RGB/ICC 显示色彩解耦)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct YuvParams {
    pub(crate) matrix: YuvMatrix,
    pub(crate) full_range: bool,
}

/// 容器/码流解析出的 CICP 四元组。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cicp {
    pub(crate) primaries: u16,
    pub(crate) transfer: u16,
    pub(crate) matrix: u16,
    pub(crate) full_range: bool,
}

/// 从容器 `nclx`、文件是否声明 MIAF brand、以及 HEVC SPS VUI 解析出有效 CICP,
/// 再把色彩决策拆成两条独立轴:
///
/// - **Axis 1 (YUV→RGB)**:`matrix` 与 `full_range`
///   1. 容器显式 `colr(nclx)` 最高优先(主项优先,`grid` 无根 `nclx` 时回退首输入);
///      `nclx.matrix == 2`(unspecified)在一般 HEIF 中回退 VUI,其余按默认 6。
///   2. 无容器 `nclx` 时**区分 MIAF 与一般 HEIF**:
///      - **MIAF**(ISO/IEC 23000-22:2019/Amd 2:2021 §7.3.6.4):容器默认
///        `primaries=1 / transfer=13 / matrix=6 / Full`,优先于码流 VUI(即使只有 ICC)。
///      - **一般 HEIF**(未声明 MIAF brand):优先采用码流 SPS VUI;VUI 亦缺席时按
///        HEVC H.265 §E.3.1 默认 `Limited / matrix=6`。
///   3. 矩阵接受集 = `{0 identity, 1 BT.709, 5 ≡ 6 BT.601}`;集外拒绝(不猜色)。
///
/// - **Axis 2 (RGB→显示)**:`primaries` / `transfer` 与嵌入 ICC
///   - 若存在嵌入 ICC(`colr(prof/rICC)`):无论 `icm=1` 还是 `icm=0`,均**不过**
///     primaries/transfer 闸——`icm=1` 时交既有 `icm::prepare`(支持 Display P3 ICC
///     及宽色输出;坏 ICC 或 CMM 失败按 `icm.rs` 既定语义记 stderr 面包屑并降级为
///     未管理 RGB 显示),`icm=0` 时跳过 ICC 变换直接显示解码 RGB(与 PNG/JPEG 一致)。
///   - 若**无嵌入 ICC**:校验有效 `(primaries, transfer)` 属于 SDR 接受集:
///     - `primaries ∈ {1 (BT.709/sRGB), 2 (unspecified→1), 5 (BT.470BG), 6 (SMPTE 170M)}`
///     - `transfer ∈ {13 (sRGB), 2 (unspecified→13), 1 (BT.709), 6 (SMPTE 170M)}`
///
///     集外(如 HDR PQ=16、HLG=18、线性=8、BT.2020=9、无 ICC 的 P3=12)一律用户级拒绝。
#[cfg(test)]
pub(crate) fn resolve_color(
    is_miaf: bool,
    nclx: Option<Cicp>,
    vui: Option<Cicp>,
    has_icc: bool,
) -> Result<YuvParams, String> {
    resolve_color_with_cicp(is_miaf, nclx, vui, has_icc).map(|(yuv, _)| yuv)
}

fn resolve_color_with_cicp(
    is_miaf: bool,
    nclx: Option<Cicp>,
    vui: Option<Cicp>,
    has_icc: bool,
) -> Result<(YuvParams, Cicp), String> {
    let effective = match nclx {
        Some(c) => {
            // 显式容器 nclx 最高优先;matrix=2(unspecified)仅在不猜色的前提下
            // 参照 VUI 或落入标准 BT.601 默认(与 B3 修订一致)。
            let matrix = if c.matrix == 2 {
                if !is_miaf {
                    vui.map(|v| v.matrix).filter(|&m| m != 2).unwrap_or(6)
                } else {
                    6
                }
            } else {
                c.matrix
            };
            Cicp { matrix, ..c }
        }
        None if is_miaf => {
            // ISO/IEC 23000-22:2019/Amd 2:2021 §7.3.6.4:
            // MIAF 编码项缺 CICP 时按 primaries=1 / transfer=13 / matrix=6 / Full,
            // 优先于码流 VUI。
            Cicp {
                primaries: 1,
                transfer: 13,
                matrix: 6,
                full_range: true,
            }
        }
        None => match vui {
            Some(v) => Cicp {
                primaries: v.primaries,
                transfer: v.transfer,
                matrix: if v.matrix == 2 { 6 } else { v.matrix },
                full_range: v.full_range,
            },
            None => Cicp {
                primaries: 2,
                transfer: 2,
                matrix: 6,
                full_range: false,
            },
        },
    };

    // Axis 1: YUV → RGB matrix gate (always enforced, even with ICC or icm=0).
    let matrix = match effective.matrix {
        0 => YuvMatrix::Identity,
        1 => YuvMatrix::Bt709,
        5 | 6 => YuvMatrix::Bt601,
        other => {
            return Err(format!(
                "colour matrix {other} is outside the accepted set (0/1/5/6) — refusing to guess the colour transform"
            ));
        }
    };

    // Axis 2: RGB primaries/transfer gate (only when no embedded ICC is present).
    if !has_icc {
        if !matches!(effective.primaries, 1 | 2 | 5 | 6) {
            return Err(format!(
                "colour primaries {} without embedded ICC is outside the accepted SDR set (1/2/5/6) — refusing to guess",
                effective.primaries
            ));
        }
        if !matches!(effective.transfer, 13 | 2 | 1 | 6) {
            return Err(format!(
                "colour transfer {} without embedded ICC is outside the accepted SDR set (13/2/1/6) — refusing to guess",
                effective.transfer
            ));
        }
    }

    Ok((
        YuvParams {
            matrix,
            full_range: effective.full_range,
        },
        effective,
    ))
}

/// 解析 HEIF 字节并解码静态主图(SDR 入口,向后兼容既有测试)。
#[cfg(test)]
pub(crate) fn decode_still(
    bytes: &[u8],
    max_frame_bytes: usize,
    terminate: &AtomicBool,
) -> Result<HeicOutcome, String> {
    decode_still_with_hdr(bytes, max_frame_bytes, 0.0, terminate)
}

/// 解析 HEIF 字节并解码静态主图;若容器在 `altr` 实体组中携带与当前主图
/// 配对的 ISO 21496-1 `tmap` 派生项(`dimg [primary, gain]`),且调用方
/// 传入的显示器 HDR headroom > 0 且增益权重 > 0,则同步解码增益平面供
/// 线性光 HDR 合成。可选 HDR 路径上任何解析/解码/预算异常仅记 stderr
/// 面包屑并安全回退到 SDR 底图(绝不阻断主图显示);仅 `terminate` 立即中止。
pub(crate) fn decode_still_with_hdr(
    bytes: &[u8],
    max_frame_bytes: usize,
    hdr_headroom_stops: f64,
    terminate: &AtomicBool,
) -> Result<HeicOutcome, String> {
    if bytes.len() as u64 > MAX_INPUT_BYTES {
        return Err(format!(
            "HEIC input {} MiB exceeds the {} MiB budget",
            bytes.len() / (1024 * 1024),
            MAX_INPUT_BYTES / (1024 * 1024)
        ));
    }
    if terminate.load(Ordering::Relaxed) {
        return Ok(HeicOutcome::Terminated);
    }

    let file = HeifFile::parse_borrowed(bytes).map_err(|e| format!("HEIF parse failed: {e}"))?;
    let meta = match file.meta.as_ref() {
        Some(m) => m,
        None => {
            if file.has_moov() || file.file_type.classify().image_sequence {
                return Err(
                    "HEIC image sequences without a primary still image are not supported"
                        .to_string(),
                );
            }
            return Err("HEIF container has no meta box".to_string());
        }
    };
    let Some(primary_id) = meta.primary_item_id else {
        if file.has_moov() || file.file_type.classify().image_sequence {
            return Err(
                "HEIC image sequences without a primary still image are not supported".to_string(),
            );
        }
        return Err("HEIF meta box has no primary item (pitm)".to_string());
    };

    let root = oxideav_heif::build_primary_graph(&file)
        .map_err(|e| format!("HEIF primary graph failed: {e}"))?;

    // B1: 沿 pitm → dimg → ipma 判定编码格式;若为 AV1(av01 / av1C)则交回 AVIF 臂。
    if is_av1_graph(&root) {
        return Ok(HeicOutcome::HandToAvif);
    }

    let is_miaf = file.file_type.classify().miaf;

    let base_res = match &root.kind {
        ImageKind::Coded(FOURCC_HVC1) => {
            decode_standalone_hvc1(&file, meta, &root, is_miaf, max_frame_bytes, terminate)?
        }
        ImageKind::Coded(FOURCC_HEV1) => {
            return Err(
                "HEIC item type 'hev1' (in-band parameter sets) is not supported".to_string(),
            );
        }
        ImageKind::Coded(fourcc) => {
            return Err(format!(
                "HEIF coded item type '{}' is not supported by the HEIC decoder",
                fourcc_str(fourcc)
            ));
        }
        ImageKind::Grid(grid) => decode_grid_hvc1(
            &file,
            meta,
            &root,
            *grid,
            is_miaf,
            max_frame_bytes,
            terminate,
        )?,
        ImageKind::Identity => {
            return Err("HEIC 'iden' derived images are not supported in phase 1".to_string());
        }
        ImageKind::Overlay(_) => {
            return Err("HEIC 'iovl' overlay images are not supported in phase 1".to_string());
        }
        ImageKind::ToneMap(_) => {
            return Err(
                "HEIC 'tmap' tone-map / HDR gain-map primary items are not supported".to_string(),
            );
        }
        ImageKind::Tiled(_) => {
            return Err("HEIC 'tili' tiled items are not supported".to_string());
        }
        ImageKind::ColourFormatEnhancement(_) => {
            return Err("HEIC 'cfen' items are not supported".to_string());
        }
        _ => {
            return Err(format!(
                "unsupported HEIF primary item type '{}'",
                fourcc_str(&root.item.item_type)
            ));
        }
    };

    let Some((mut img, base_decoded_px)) = base_res else {
        return Ok(HeicOutcome::Terminated);
    };

    // ISO 21496-1 可选 HDR 增益图发现:结构化遍历包含 pitm 的 `altr` 组,
    // 识别 `tmap` 派生项及 `dimg [primary_id, gain_id]`(绝不混用 `auxl`)。
    if let Some((tmap_id, gain_id)) = find_paired_tmap(meta, primary_id) {
        match try_decode_paired_gain_map(
            &file,
            meta,
            tmap_id,
            gain_id,
            is_miaf,
            base_decoded_px,
            max_frame_bytes,
            hdr_headroom_stops,
            terminate,
        ) {
            GainMapAttempt::Terminated => return Ok(HeicOutcome::Terminated),
            GainMapAttempt::NotNeeded { valid_metadata } => {
                img.has_gain_map = valid_metadata;
            }
            GainMapAttempt::Decoded(gm) => {
                img.has_gain_map = true;
                img.gain_map = Some(gm);
            }
            GainMapAttempt::Degraded(reason) => {
                eprintln!("riviv: heic: optional HDR gain map degraded to SDR base ({reason})");
            }
        }
    }

    Ok(HeicOutcome::Decoded(Box::new(img)))
}

/// 判断主图派生图是否属于 AV1(`av01` / `av1C`),供 B1 互斥交回 AVIF 臂。
fn is_av1_graph(root: &ImageNode) -> bool {
    let coded = root.coded_items();
    !coded.is_empty()
        && coded.iter().all(|n| {
            matches!(n.kind, ImageKind::Coded(t) if t == *b"av01") || n.properties.av1c().is_some()
        })
}

/// 校验节点上所有 `essential` 属性与 `pred` 引用(fail-closed 白名单)。
fn validate_node_properties(meta: &oxideav_heif::Meta, node: &ImageNode) -> Result<(), String> {
    let id = node.item.id;
    // B4: 主图解码路径上若存在 pred 引用(依赖前序参考帧),首期显式拒绝。
    if !meta.references_from(id, &reference::PRED).is_empty() {
        return Err(format!(
            "HEIC item {id} requires predictive reference frames ('pred'), which is not supported"
        ));
    }
    let unknown_ess = node.properties.unsupported_essential();
    if !unknown_ess.is_empty() {
        let names: Vec<String> = unknown_ess.iter().map(fourcc_str).collect();
        return Err(format!(
            "HEIC item {id} has unsupported essential property: {}",
            names.join(", ")
        ));
    }
    for entry in &node.properties.entries {
        if matches!(entry.property, Property::Rref(_)) {
            return Err(format!(
                "HEIC item {id} carries 'rref' (predictive reference property), which is not supported"
            ));
        }
        if !entry.essential {
            continue;
        }
        let supported = match &entry.property {
            Property::Ispe(_)
            | Property::Pixi(_)
            | Property::PixiExtended(_)
            | Property::Colr(_)
            | Property::HvcC(_)
            | Property::Clap(_)
            | Property::Irot(_)
            | Property::Imir(_) => true,
            Property::Pasp(p) => p.is_square(),
            _ => false,
        };
        if !supported {
            return Err(format!(
                "HEIC item {id} has unsupported essential property '{}'",
                fourcc_str(&entry.property.box_type())
            ));
        }
    }
    Ok(())
}

/// 从 `ItemProperties` 提取容器 `colr(nclx)` 与 `colr(prof/rICC)`。
fn extract_colr(props: &oxideav_heif::ItemProperties) -> (Option<Cicp>, Option<Vec<u8>>) {
    let nclx = props.nclx().and_then(|c| match c {
        Colr::Nclx {
            primaries,
            transfer,
            matrix,
            full_range,
        } => Some(Cicp {
            primaries: *primaries,
            transfer: *transfer,
            matrix: *matrix,
            full_range: *full_range,
        }),
        _ => None,
    });
    let icc = props.icc_profile().map(|b| b.to_vec());
    (nclx, icc)
}

/// 将 `hvcC` 参数集数组与项内长度前缀 NAL 拼装为 Annex B 码流。
pub(crate) fn build_annex_b(hvcc: &HevcConfig, item_data: &[u8]) -> Result<Vec<u8>, String> {
    let coded_nals = split_length_prefixed(item_data, hvcc.length_size)
        .map_err(|e| format!("HEVC NAL split failed: {e}"))?;
    if coded_nals.is_empty() {
        return Err("HEVC item contains no NAL units".to_string());
    }
    let ps_bytes: usize = hvcc
        .arrays
        .iter()
        .flat_map(|a| a.nal_units.iter())
        .map(|n| 4 + n.len())
        .sum();
    let coded_bytes: usize = coded_nals.iter().map(|n| 4 + n.len()).sum();
    let mut out = Vec::with_capacity(ps_bytes + coded_bytes);
    for arr in &hvcc.arrays {
        for nal in &arr.nal_units {
            if nal.is_empty() {
                continue;
            }
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
    }
    for nal in coded_nals {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    Ok(out)
}

/// 从 `hvcC` 的 SPS NAL(经锁版 `heifer-hevc-dec =1.7.0` 的 `params::Sps::parse`)
/// 提取完整 VUI 四元组,以区分「无 VUI」与「显式 matrix=2」,并获取无 ICC 时所需的
/// `colour_primaries` / `transfer_characteristics`。
fn parse_sps_vui(hvcc: &HevcConfig) -> Option<Cicp> {
    for sps_nal in hvcc.nal_units_of_type(NAL_SPS) {
        let Ok(unit) = heifer_hevc_dec::nal::NalUnit::parse(sps_nal) else {
            continue;
        };
        let Ok(sps) = heifer_hevc_dec::params::Sps::parse(&unit.rbsp) else {
            continue;
        };
        if let Some(vui) = sps.vui {
            return Some(Cicp {
                primaries: u16::from(vui.colour_primaries),
                transfer: u16::from(vui.transfer_characteristics),
                matrix: u16::from(vui.matrix_coeffs),
                full_range: vui.video_full_range_flag,
            });
        }
        return None;
    }
    None
}

/// 预算推演:根据节点 `ipma` 变换链预检尺寸(`clap`/`irot`/`imir`),不分配像素缓冲。
fn predict_transformed_size(
    mut w: u32,
    mut h: u32,
    props: &oxideav_heif::ItemProperties,
) -> Result<(u32, u32), String> {
    if w == 0 || h == 0 {
        return Err("HEIC image has zero dimensions".to_string());
    }
    for entry in props.transformative() {
        match &entry.property {
            Property::Clap(c) => {
                let rect = c
                    .resolve(w, h)
                    .map_err(|e| format!("HEIC clap invalid: {e}"))?;
                w = rect.width;
                h = rect.height;
            }
            Property::Irot(r) => {
                if (r.angle & 1) == 1 {
                    std::mem::swap(&mut w, &mut h);
                }
            }
            Property::Imir(_) => {}
            Property::Iscl(_) if entry.essential => {
                return Err("HEIC essential 'iscl' scaling is not supported".to_string());
            }
            _ => {}
        }
    }
    Ok((w, h))
}

/// 校验像素数与目标缓冲字节预算。
fn check_buffer_budget(
    w: u32,
    h: u32,
    bit_depth: u8,
    max_frame_bytes: usize,
) -> Result<(), String> {
    if w == 0 || h == 0 {
        return Err("HEIC image has zero dimensions".to_string());
    }
    let px = u64::from(w)
        .checked_mul(u64::from(h))
        .ok_or_else(|| "HEIC dimensions overflow".to_string())?;
    if px > MAX_DECODE_PIXELS {
        return Err(format!(
            "HEIC image {w}x{h} ({px} px) exceeds the {MAX_DECODE_PIXELS}-pixel limit"
        ));
    }
    let per_px: usize = if bit_depth > 8 { 8 } else { 4 };
    let bytes = usize::try_from(px)
        .ok()
        .and_then(|p| p.checked_mul(per_px))
        .ok_or_else(|| "HEIC buffer size exceeds addressable memory".to_string())?;
    if bytes > max_frame_bytes {
        return Err("HEIC image exceeds the decode budget".to_string());
    }
    Ok(())
}

/// 校验解码出的 `heifer::Frame` 平面几何、位深与采样格式。
fn validate_decoded_frame(frame: &Frame, matrix: YuvMatrix) -> Result<(u32, u32, u8), String> {
    let w = frame.widths[0];
    let h = frame.heights[0];
    if w == 0 || h == 0 {
        return Err("decoded HEVC frame has zero dimensions".to_string());
    }
    if frame.bit_depth[0] != frame.bit_depth[1] {
        return Err(format!(
            "mismatched HEVC luma/chroma bit depth ({}/{})",
            frame.bit_depth[0], frame.bit_depth[1]
        ));
    }
    let depth = frame.bit_depth[0];
    if !matches!(depth, 8 | 10 | 12) {
        return Err(format!(
            "HEVC bit depth {depth} is outside the supported set (8/10/12)"
        ));
    }
    let y_need = (w as usize)
        .checked_mul(h as usize)
        .ok_or_else(|| "HEVC luma plane size overflow".to_string())?;
    if frame.planes[0].len() < y_need {
        return Err("decoded HEVC luma plane shorter than declared dimensions".to_string());
    }
    match frame.chroma_format {
        0 => {}
        1..=3 => {
            if matrix == YuvMatrix::Identity && frame.chroma_format != 3 {
                return Err(format!(
                    "identity colour matrix (0) requires 4:4:4 chroma, got chroma_format_idc={}",
                    frame.chroma_format
                ));
            }
            let (sx, sy) = match frame.chroma_format {
                1 => (1u32, 1u32),
                2 => (1u32, 0u32),
                _ => (0u32, 0u32),
            };
            let need_cw = w.div_ceil(1 << sx);
            let need_ch = h.div_ceil(1 << sy);
            for c in [1usize, 2usize] {
                if frame.widths[c] < need_cw || frame.heights[c] < need_ch {
                    return Err(format!(
                        "decoded HEVC chroma plane {c} ({}x{}) smaller than required ({need_cw}x{need_ch})",
                        frame.widths[c], frame.heights[c]
                    ));
                }
                let c_need = (frame.widths[c] as usize)
                    .checked_mul(frame.heights[c] as usize)
                    .ok_or_else(|| "HEVC chroma plane size overflow".to_string())?;
                if frame.planes[c].len() < c_need {
                    return Err(format!("decoded HEVC chroma plane {c} truncated"));
                }
            }
        }
        other => {
            return Err(format!("unsupported HEVC chroma_format_idc {other}"));
        }
    }
    Ok((w, h, depth))
}

/// 独立 `hvc1` 主图解码路径。返回 `Ok(None)` 表示收到取消信号。
fn decode_standalone_hvc1(
    file: &HeifFile<&[u8]>,
    meta: &oxideav_heif::Meta,
    root: &ImageNode,
    is_miaf: bool,
    max_frame_bytes: usize,
    terminate: &AtomicBool,
) -> Result<Option<(HeicImage, u64)>, String> {
    validate_node_properties(meta, root)?;
    let hvcc = root
        .properties
        .hvcc()
        .ok_or_else(|| format!("HEIC item {} is missing hvcC", root.item.id))?;
    let declared_depth = hvcc.bit_depth_luma().max(hvcc.bit_depth_chroma());
    let (iw, ih) = root
        .ispe()
        .ok_or_else(|| format!("HEIC item {} is missing required ispe", root.item.id))?;
    check_buffer_budget(iw, ih, declared_depth, max_frame_bytes)?;
    let (ow, oh) = predict_transformed_size(iw, ih, &root.properties)?;
    check_buffer_budget(ow, oh, declared_depth, max_frame_bytes)?;

    let (nclx, icc) = extract_colr(&root.properties);
    let vui = parse_sps_vui(hvcc);
    let (yuv, base_cicp) = resolve_color_with_cicp(is_miaf, nclx, vui, icc.is_some())?;

    if terminate.load(Ordering::Relaxed) {
        return Ok(None);
    }

    let payload = file
        .item_data(root.item.id)
        .map_err(|e| format!("HEIC item {} data failed: {e}", root.item.id))?;
    let annex_b = build_annex_b(hvcc, &payload)?;
    let frame = heifer_hevc_dec::decode_picture(&annex_b, decode_options())
        .map_err(|e| format!("HEVC decode failed: {e}"))?;

    if terminate.load(Ordering::Relaxed) {
        return Ok(None);
    }

    // 复核实际解码尺寸与位深(不轻信 ispe/hvcC)。
    let (w, h, depth) = validate_decoded_frame(&frame, yuv.matrix)?;
    check_buffer_budget(w, h, depth, max_frame_bytes)?;
    let (out_w, out_h) = predict_transformed_size(w, h, &root.properties)?;
    check_buffer_budget(out_w, out_h, depth, max_frame_bytes)?;

    let mut rgb = convert_frame_to_rgb_buffer(&frame, yuv, depth);
    // 立即释放解码平面,避免与后续变换/ICM 缓冲叠加峰值内存。
    drop(frame);

    let (final_w, final_h) = apply_rgb_transforms(&mut rgb, w, h, &root.properties)?;
    debug_assert_eq!((final_w, final_h), (out_w, out_h));

    Ok(Some((
        HeicImage {
            width: final_w,
            height: final_h,
            pixels: rgb,
            base_cicp,
            icc,
            has_gain_map: false,
            gain_map: None,
        },
        u64::from(w) * u64::from(h),
    )))
}

/// 全 `hvc1` `grid` 派生主图解码路径:逐 tile 串行解码并直写目标 RGB 缓冲,
/// 每片立即释放 HEVC 平面,在 tile 之间轮询 `terminate`,并校验头/实双预算。
fn decode_grid_hvc1(
    file: &HeifFile<&[u8]>,
    meta: &oxideav_heif::Meta,
    root: &ImageNode,
    grid: GridDescriptor,
    is_miaf: bool,
    max_frame_bytes: usize,
    terminate: &AtomicBool,
) -> Result<Option<(HeicImage, u64)>, String> {
    validate_node_properties(meta, root)?;
    let rows = u32::from(grid.rows);
    let cols = u32::from(grid.columns);
    let expected_tiles = grid.tile_count();
    if expected_tiles == 0 || root.inputs.len() != expected_tiles {
        return Err(format!(
            "HEIC grid declares {}x{} tiles but has {} inputs",
            grid.rows,
            grid.columns,
            root.inputs.len()
        ));
    }

    // 1. 头信息校验与全 tile 工作量预闸(解码前拦截伪造大 grid)。
    let mut header_tile_px: u64 = 0;
    let mut declared_tile_out: Option<(u32, u32)> = None;
    let mut declared_max_depth: u8 = 8;

    for tile in &root.inputs {
        match &tile.kind {
            ImageKind::Coded(FOURCC_HVC1) => {}
            ImageKind::Coded(fourcc) => {
                return Err(format!(
                    "HEIC grid tile {} has unsupported codec type '{}'",
                    tile.item.id,
                    fourcc_str(fourcc)
                ));
            }
            _ => {
                return Err(format!(
                    "HEIC grid tile {} is a nested derived item, which is not supported in phase 1",
                    tile.item.id
                ));
            }
        }
        validate_node_properties(meta, tile)?;
        let hvcc = tile
            .properties
            .hvcc()
            .ok_or_else(|| format!("HEIC grid tile {} is missing hvcC", tile.item.id))?;
        declared_max_depth = declared_max_depth
            .max(hvcc.bit_depth_luma())
            .max(hvcc.bit_depth_chroma());
        let (tw, th) = tile
            .ispe()
            .ok_or_else(|| format!("HEIC grid tile {} is missing required ispe", tile.item.id))?;
        let tpx = u64::from(tw)
            .checked_mul(u64::from(th))
            .ok_or_else(|| "HEIC grid tile area overflow".to_string())?;
        header_tile_px = header_tile_px
            .checked_add(tpx)
            .ok_or_else(|| "HEIC grid total pixel work overflow".to_string())?;
        if header_tile_px > MAX_DECODE_PIXELS {
            return Err(format!(
                "HEIC grid total tile work ({header_tile_px} px) exceeds the {MAX_DECODE_PIXELS}-pixel limit"
            ));
        }
        let (otw, oth) = predict_transformed_size(tw, th, &tile.properties)?;
        match declared_tile_out {
            None => declared_tile_out = Some((otw, oth)),
            Some(prev) if prev != (otw, oth) => {
                return Err(format!(
                    "HEIC grid tile {} declared size {}x{} disagrees with first tile {}x{}",
                    tile.item.id, otw, oth, prev.0, prev.1
                ));
            }
            Some(_) => {}
        }
    }

    if let Some((otw, oth)) = declared_tile_out {
        let cover_w = u64::from(otw) * u64::from(cols);
        let cover_h = u64::from(oth) * u64::from(rows);
        if cover_w < u64::from(grid.output_width) || cover_h < u64::from(grid.output_height) {
            return Err(format!(
                "HEIC grid tiles ({cols}x{rows} of {otw}x{oth}) do not cover declared output {}x{}",
                grid.output_width, grid.output_height
            ));
        }
    }

    check_buffer_budget(
        grid.output_width,
        grid.output_height,
        declared_max_depth,
        max_frame_bytes,
    )?;
    let (pred_root_w, pred_root_h) =
        predict_transformed_size(grid.output_width, grid.output_height, &root.properties)?;
    check_buffer_budget(
        pred_root_w,
        pred_root_h,
        declared_max_depth,
        max_frame_bytes,
    )?;

    // 2. 色彩解析:主项 colr 优先,缺席时回退首 dimg 输入。
    let (root_nclx, root_icc) = extract_colr(&root.properties);
    let (first_nclx, first_icc) = extract_colr(&root.inputs[0].properties);
    let nclx = root_nclx.or(first_nclx);
    let icc = root_icc.or(first_icc);
    let first_hvcc = root.inputs[0]
        .properties
        .hvcc()
        .ok_or_else(|| "HEIC grid first tile is missing hvcC".to_string())?;
    let first_vui = parse_sps_vui(first_hvcc);
    let (yuv, base_cicp) = resolve_color_with_cicp(is_miaf, nclx, first_vui, icc.is_some())?;

    // 3. 逐 tile 串行解码并直写目标 RGB 画布(grid.output_width × grid.output_height)。
    let out_w = grid.output_width;
    let out_h = grid.output_height;
    let mut actual_decoded_px: u64 = 0;
    let mut tile_dims: Option<(u32, u32)> = None;
    let mut grid_depth: Option<u8> = None;
    let mut canvas: Option<HeicPixels> = None;

    for (idx, tile) in root.inputs.iter().enumerate() {
        if terminate.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let hvcc = tile
            .properties
            .hvcc()
            .ok_or_else(|| format!("HEIC grid tile {} is missing hvcC", tile.item.id))?;
        let payload = file
            .item_data(tile.item.id)
            .map_err(|e| format!("HEIC grid tile {} data failed: {e}", tile.item.id))?;
        let annex_b = build_annex_b(hvcc, &payload)?;
        let frame = heifer_hevc_dec::decode_picture(&annex_b, decode_options())
            .map_err(|e| format!("HEIC grid tile {} decode failed: {e}", tile.item.id))?;

        let (fw, fh, depth) = validate_decoded_frame(&frame, yuv.matrix)?;
        let px = u64::from(fw)
            .checked_mul(u64::from(fh))
            .ok_or_else(|| "HEIC grid decoded tile area overflow".to_string())?;
        actual_decoded_px = actual_decoded_px
            .checked_add(px)
            .ok_or_else(|| "HEIC grid decoded pixel total overflow".to_string())?;
        if actual_decoded_px > MAX_DECODE_PIXELS {
            return Err(format!(
                "HEIC grid actual decoded work ({actual_decoded_px} px) exceeds the {MAX_DECODE_PIXELS}-pixel limit"
            ));
        }

        // 检查位深一致性,并在首片解码后按实际位深分配目标画布。
        match grid_depth {
            None => {
                check_buffer_budget(out_w, out_h, depth, max_frame_bytes)?;
                check_buffer_budget(pred_root_w, pred_root_h, depth, max_frame_bytes)?;
                grid_depth = Some(depth);
                let px_count = (out_w as usize) * (out_h as usize);
                canvas = Some(if depth > 8 {
                    HeicPixels::Rgb16(vec![0u16; px_count * 3])
                } else {
                    HeicPixels::Rgba8(vec![0u8; px_count * 4])
                });
            }
            Some(prev) if prev != depth => {
                return Err(format!(
                    "HEIC grid tile {} bit depth {depth} disagrees with first tile {prev}",
                    tile.item.id
                ));
            }
            Some(_) => {}
        }

        let has_tile_transforms = tile.properties.transformative().next().is_some();
        let (eff_tw, eff_th) = if has_tile_transforms {
            predict_transformed_size(fw, fh, &tile.properties)?
        } else {
            (fw, fh)
        };

        // 首片确定 tile 尺寸并复核覆盖不等式;后续每片必须同尺寸。
        match tile_dims {
            None => {
                let cover_w = u64::from(eff_tw) * u64::from(cols);
                let cover_h = u64::from(eff_th) * u64::from(rows);
                if cover_w < u64::from(out_w) || cover_h < u64::from(out_h) {
                    return Err(format!(
                        "HEIC grid actual tiles ({cols}x{rows} of {eff_tw}x{eff_th}) do not cover output {out_w}x{out_h}"
                    ));
                }
                tile_dims = Some((eff_tw, eff_th));
            }
            Some(prev) if prev != (eff_tw, eff_th) => {
                return Err(format!(
                    "HEIC grid tile {} actual size {}x{} disagrees with first tile {}x{}",
                    tile.item.id, eff_tw, eff_th, prev.0, prev.1
                ));
            }
            Some(_) => {}
        }

        let row = (idx as u32) / cols;
        let col = (idx as u32) % cols;
        let dst_x = col * eff_tw;
        let dst_y = row * eff_th;

        let dst = canvas.as_mut().expect("canvas initialized on tile 0");
        if dst_x < out_w && dst_y < out_h {
            if !has_tile_transforms {
                // 常见快路径:直接从解码平面转换写入目标 RGB 缓冲,零中间拷贝。
                convert_frame_into_rect(&frame, yuv, depth, dst, (out_w, out_h), (dst_x, dst_y));
            } else {
                // 罕见路径:单个 tile 自身带变换 → 先在 tile 尺度转 RGB 并变换再拷贝。
                let mut tile_rgb = convert_frame_to_rgb_buffer(&frame, yuv, depth);
                let (tw, th) = apply_rgb_transforms(&mut tile_rgb, fw, fh, &tile.properties)?;
                debug_assert_eq!((tw, th), (eff_tw, eff_th));
                blit_rgb_rect(&tile_rgb, (tw, th), dst, (out_w, out_h), (dst_x, dst_y));
            }
        }
        // 显式释放当前 tile 的 HEVC 平面。
        drop(frame);
    }

    if terminate.load(Ordering::Relaxed) {
        return Ok(None);
    }

    let _depth = grid_depth.ok_or_else(|| "HEIC grid decoded no tiles".to_string())?;
    let mut rgb = canvas.ok_or_else(|| "HEIC grid produced no canvas".to_string())?;

    // 4. 在根画布上按 ipma 关联序执行 clap / irot / imir(不叠加 EXIF)。
    let (final_w, final_h) = apply_rgb_transforms(&mut rgb, out_w, out_h, &root.properties)?;
    debug_assert_eq!((final_w, final_h), (pred_root_w, pred_root_h));

    Ok(Some((
        HeicImage {
            width: final_w,
            height: final_h,
            pixels: rgb,
            base_cicp,
            icc,
            has_gain_map: false,
            gain_map: None,
        },
        actual_decoded_px,
    )))
}

// ---------------------------------------------------------------------------
// 纯 Rust YUV → RGB8 / RGB16 转换核(与 ADR 0008 D3 / H.273 §8.3 同公式)
// ---------------------------------------------------------------------------

/// 预计算的标量转换系数(f64,全链路零 8-bit 截断)。
#[derive(Clone, Copy)]
struct YuvCoeffs {
    y_off: f64,
    y_scale: f64,
    mid: f64,
    c_scale: f64,
    kr_kb: Option<(f64, f64)>,
}

impl YuvCoeffs {
    fn new(yuv: YuvParams, bit_depth: u8) -> Self {
        let depth = u32::from(bit_depth);
        let max = f64::from((1u32 << depth) - 1);
        let sh = f64::from(1u32 << (depth - 8));
        let (y_off, y_scale, c_scale) = if yuv.full_range {
            (0.0, max, max)
        } else {
            (16.0 * sh, 219.0 * sh, 224.0 * sh)
        };
        let mid = f64::from(1u32 << (depth - 1));
        let kr_kb = match yuv.matrix {
            YuvMatrix::Identity => None,
            YuvMatrix::Bt709 => Some((0.2126, 0.0722)),
            YuvMatrix::Bt601 => Some((0.299, 0.114)),
        };
        Self {
            y_off,
            y_scale,
            mid,
            c_scale,
            kr_kb,
        }
    }

    #[inline(always)]
    fn ycbcr_to_rgb_norm(self, yv: f64, cb: f64, cr: f64) -> [f64; 3] {
        match self.kr_kb {
            None => [
                (cr - self.y_off) / self.y_scale,
                (yv - self.y_off) / self.y_scale,
                (cb - self.y_off) / self.y_scale,
            ],
            Some((kr, kb)) => {
                let ey = (yv - self.y_off) / self.y_scale;
                let pb = (cb - self.mid) / self.c_scale;
                let pr = (cr - self.mid) / self.c_scale;
                let r = ey + 2.0 * (1.0 - kr) * pr;
                let b = ey + 2.0 * (1.0 - kb) * pb;
                let g = (ey - kr * r - kb * b) / (1.0 - kr - kb);
                [r, g, b]
            }
        }
    }

    #[inline(always)]
    fn luma_to_rgb_norm(self, yv: f64) -> [f64; 3] {
        let g = (yv - self.y_off) / self.y_scale;
        [g, g, g]
    }
}

#[inline(always)]
fn quant_u8(v: f64) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

#[inline(always)]
fn quant_u16(v: f64) -> u16 {
    (v.clamp(0.0, 1.0) * 65535.0).round() as u16
}

/// 将单帧 `Frame` 转为紧凑的 `HeicPixels`(8-bit→`Rgba8`,>8-bit→`Rgb16`)。
pub(crate) fn convert_frame_to_rgb_buffer(
    frame: &Frame,
    yuv: YuvParams,
    bit_depth: u8,
) -> HeicPixels {
    let w = frame.widths[0];
    let h = frame.heights[0];
    let px = (w as usize) * (h as usize);
    let mut dst = if bit_depth > 8 {
        HeicPixels::Rgb16(vec![0u16; px * 3])
    } else {
        HeicPixels::Rgba8(vec![0u8; px * 4])
    };
    convert_frame_into_rect(frame, yuv, bit_depth, &mut dst, (w, h), (0, 0));
    dst
}

/// 将单帧 `Frame` 直接转换写入目标画布 `dst` 的 `dst_pos` 处,
/// 超出 `dst_dims` 的右/下边自动裁剪。色度采用 co-sited nearest。
fn convert_frame_into_rect(
    frame: &Frame,
    yuv: YuvParams,
    bit_depth: u8,
    dst: &mut HeicPixels,
    (dst_w, dst_h): (u32, u32),
    (dst_x, dst_y): (u32, u32),
) {
    let src_w = frame.widths[0];
    let src_h = frame.heights[0];
    let copy_w = src_w.min(dst_w.saturating_sub(dst_x)) as usize;
    let copy_h = src_h.min(dst_h.saturating_sub(dst_y)) as usize;
    if copy_w == 0 || copy_h == 0 {
        return;
    }

    let coeffs = YuvCoeffs::new(yuv, bit_depth);
    let y_plane = &frame.planes[0];
    let y_stride = src_w as usize;
    let dst_w_us = dst_w as usize;
    let dst_x_us = dst_x as usize;
    let dst_y_us = dst_y as usize;

    let mono = frame.chroma_format == 0;
    let (sx, sy) = match frame.chroma_format {
        1 => (1usize, 1usize),
        2 => (1usize, 0usize),
        _ => (0usize, 0usize),
    };
    let cb_plane = &frame.planes[1];
    let cr_plane = &frame.planes[2];
    let c_stride = frame.widths[1] as usize;

    match dst {
        HeicPixels::Rgba8(out) => {
            for y in 0..copy_h {
                let y_row = y * y_stride;
                let d_row = ((dst_y_us + y) * dst_w_us + dst_x_us) * 4;
                if mono {
                    for x in 0..copy_w {
                        let rgb = coeffs.luma_to_rgb_norm(f64::from(y_plane[y_row + x]));
                        let o = d_row + x * 4;
                        out[o] = quant_u8(rgb[0]);
                        out[o + 1] = quant_u8(rgb[1]);
                        out[o + 2] = quant_u8(rgb[2]);
                        out[o + 3] = 255;
                    }
                } else {
                    let c_row = (y >> sy) * c_stride;
                    for x in 0..copy_w {
                        let cx = x >> sx;
                        let rgb = coeffs.ycbcr_to_rgb_norm(
                            f64::from(y_plane[y_row + x]),
                            f64::from(cb_plane[c_row + cx]),
                            f64::from(cr_plane[c_row + cx]),
                        );
                        let o = d_row + x * 4;
                        out[o] = quant_u8(rgb[0]);
                        out[o + 1] = quant_u8(rgb[1]);
                        out[o + 2] = quant_u8(rgb[2]);
                        out[o + 3] = 255;
                    }
                }
            }
        }
        HeicPixels::Rgb16(out) => {
            for y in 0..copy_h {
                let y_row = y * y_stride;
                let d_row = ((dst_y_us + y) * dst_w_us + dst_x_us) * 3;
                if mono {
                    for x in 0..copy_w {
                        let rgb = coeffs.luma_to_rgb_norm(f64::from(y_plane[y_row + x]));
                        let o = d_row + x * 3;
                        out[o] = quant_u16(rgb[0]);
                        out[o + 1] = quant_u16(rgb[1]);
                        out[o + 2] = quant_u16(rgb[2]);
                    }
                } else {
                    let c_row = (y >> sy) * c_stride;
                    for x in 0..copy_w {
                        let cx = x >> sx;
                        let rgb = coeffs.ycbcr_to_rgb_norm(
                            f64::from(y_plane[y_row + x]),
                            f64::from(cb_plane[c_row + cx]),
                            f64::from(cr_plane[c_row + cx]),
                        );
                        let o = d_row + x * 3;
                        out[o] = quant_u16(rgb[0]);
                        out[o + 1] = quant_u16(rgb[1]);
                        out[o + 2] = quant_u16(rgb[2]);
                    }
                }
            }
        }
    }
}

/// 将已变换的单个 tile RGB 缓冲拷贝到 grid 目标画布的 `dst_pos` 处(越界裁剪)。
fn blit_rgb_rect(
    src: &HeicPixels,
    (src_w, src_h): (u32, u32),
    dst: &mut HeicPixels,
    (dst_w, dst_h): (u32, u32),
    (dst_x, dst_y): (u32, u32),
) {
    let copy_w = src_w.min(dst_w.saturating_sub(dst_x)) as usize;
    let copy_h = src_h.min(dst_h.saturating_sub(dst_y)) as usize;
    if copy_w == 0 || copy_h == 0 {
        return;
    }
    match (src, dst) {
        (HeicPixels::Rgba8(s), HeicPixels::Rgba8(d)) => {
            for y in 0..copy_h {
                let s_off = y * (src_w as usize) * 4;
                let d_off = ((dst_y as usize + y) * (dst_w as usize) + dst_x as usize) * 4;
                d[d_off..d_off + copy_w * 4].copy_from_slice(&s[s_off..s_off + copy_w * 4]);
            }
        }
        (HeicPixels::Rgb16(s), HeicPixels::Rgb16(d)) => {
            for y in 0..copy_h {
                let s_off = y * (src_w as usize) * 3;
                let d_off = ((dst_y as usize + y) * (dst_w as usize) + dst_x as usize) * 3;
                d[d_off..d_off + copy_w * 3].copy_from_slice(&s[s_off..s_off + copy_w * 3]);
            }
        }
        _ => unreachable!("tile and canvas share the same HeicPixels variant"),
    }
}

// ---------------------------------------------------------------------------
// RGB 域几何变换:按 ipma 关联序执行 clap / irot / imir(ISO/IEC 23008-12 §6.3)
// ---------------------------------------------------------------------------

/// 按 `ipma` 关联序就地应用 `clap` / `irot` / `imir`,返回最终 `(width, height)`。
fn apply_rgb_transforms(
    pixels: &mut HeicPixels,
    mut w: u32,
    mut h: u32,
    props: &oxideav_heif::ItemProperties,
) -> Result<(u32, u32), String> {
    for entry in props.transformative() {
        match &entry.property {
            Property::Clap(clap) => {
                let rect = clap
                    .resolve(w, h)
                    .map_err(|e| format!("HEIC clap invalid: {e}"))?;
                crop_rgb_in_place(pixels, w, rect.x, rect.y, rect.width, rect.height);
                w = rect.width;
                h = rect.height;
            }
            Property::Irot(irot) => {
                let (nw, nh) = rotate_rgb_in_place(pixels, w, h, irot.angle & 3);
                w = nw;
                h = nh;
            }
            Property::Imir(imir) => {
                mirror_rgb_in_place(pixels, w, h, imir.axis & 1);
            }
            Property::Iscl(_) if entry.essential => {
                return Err("HEIC essential 'iscl' scaling is not supported".to_string());
            }
            _ => {}
        }
    }
    Ok((w, h))
}

fn crop_rgb_in_place(pixels: &mut HeicPixels, src_w: u32, x: u32, y: u32, dst_w: u32, dst_h: u32) {
    match pixels {
        HeicPixels::Rgba8(buf) => {
            *buf = crop_interleaved(
                buf,
                src_w as usize,
                4,
                x as usize,
                y as usize,
                dst_w as usize,
                dst_h as usize,
            );
        }
        HeicPixels::Rgb16(buf) => {
            *buf = crop_interleaved(
                buf,
                src_w as usize,
                3,
                x as usize,
                y as usize,
                dst_w as usize,
                dst_h as usize,
            );
        }
    }
}

fn crop_interleaved<T: Copy>(
    src: &[T],
    src_w: usize,
    ch: usize,
    x: usize,
    y: usize,
    dst_w: usize,
    dst_h: usize,
) -> Vec<T> {
    let mut out = Vec::with_capacity(dst_w * dst_h * ch);
    for row in 0..dst_h {
        let start = ((y + row) * src_w + x) * ch;
        out.extend_from_slice(&src[start..start + dst_w * ch]);
    }
    out
}

/// `irot` (§6.5.10):`angle × 90°` 逆时针旋转(1=90° CCW,2=180°,3=270° CCW=90° CW)。
fn rotate_rgb_in_place(pixels: &mut HeicPixels, w: u32, h: u32, angle: u8) -> (u32, u32) {
    let angle = angle & 3;
    if angle == 0 {
        return (w, h);
    }
    let (ow, oh) = if (angle & 1) == 1 { (h, w) } else { (w, h) };
    match pixels {
        HeicPixels::Rgba8(buf) => {
            *buf = rotate_interleaved(buf, w as usize, h as usize, 4, angle);
        }
        HeicPixels::Rgb16(buf) => {
            *buf = rotate_interleaved(buf, w as usize, h as usize, 3, angle);
        }
    }
    (ow, oh)
}

fn rotate_interleaved<T: Copy + Default>(
    src: &[T],
    w: usize,
    h: usize,
    ch: usize,
    angle: u8,
) -> Vec<T> {
    let (ow, oh) = if (angle & 1) == 1 { (h, w) } else { (w, h) };
    let mut out = vec![T::default(); ow * oh * ch];
    for y in 0..h {
        for x in 0..w {
            let (nx, ny) = match angle {
                1 => (y, w - 1 - x),
                2 => (w - 1 - x, h - 1 - y),
                _ => (h - 1 - y, x),
            };
            let s = (y * w + x) * ch;
            let d = (ny * ow + nx) * ch;
            out[d..d + ch].copy_from_slice(&src[s..s + ch]);
        }
    }
    out
}

/// `imir` (§6.5.12):`axis == 0` 垂直翻转(上下对调),`axis == 1` 水平翻转(左右对调)。
fn mirror_rgb_in_place(pixels: &mut HeicPixels, w: u32, h: u32, axis: u8) {
    match pixels {
        HeicPixels::Rgba8(buf) => mirror_interleaved(buf, w as usize, h as usize, 4, axis),
        HeicPixels::Rgb16(buf) => mirror_interleaved(buf, w as usize, h as usize, 3, axis),
    }
}

fn mirror_interleaved<T: Copy>(buf: &mut [T], w: usize, h: usize, ch: usize, axis: u8) {
    let row_len = w * ch;
    if (axis & 1) == 0 {
        // axis 0: vertical flip (exchange top and bottom rows).
        for y in 0..h / 2 {
            let top = y * row_len;
            let bot = (h - 1 - y) * row_len;
            let (lo, hi) = buf.split_at_mut(bot);
            lo[top..top + row_len].swap_with_slice(&mut hi[..row_len]);
        }
    } else {
        // axis 1: horizontal flip (exchange left and right pixels in each row).
        for y in 0..h {
            let row = &mut buf[y * row_len..(y + 1) * row_len];
            for x in 0..w / 2 {
                let left = x * ch;
                let right = (w - 1 - x) * ch;
                for c in 0..ch {
                    row.swap(left + c, right + c);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// ISO 21496-1 增益图 HDR 发现、解码与线性光 scRGB 合成(ADR 0011)
// ---------------------------------------------------------------------------

enum GainMapAttempt {
    Terminated,
    NotNeeded { valid_metadata: bool },
    Decoded(HeicGainMap),
    Degraded(String),
}

/// 按结构在 `meta` 中查找与当前主图 `primary_id` 配对的 ISO 21496-1
/// `altr` / `tmap` 派生项及其 `dimg [primary_id, gain_id]` 引用
/// (ISO/IEC 23008-12:2025/Amd 1 §6.6.2.4 + MIAF Amd 1 §7.3.11.5)。
/// 绝不把 `auxl` 辅助项当作 ISO 21496-1 `tmap`。
pub(crate) fn find_paired_tmap(meta: &oxideav_heif::Meta, primary_id: u32) -> Option<(u32, u32)> {
    for group in meta.groups_containing(primary_id, &FOURCC_ALTR) {
        for &entity_id in &group.entity_ids {
            if entity_id == primary_id {
                continue;
            }
            let Some(item) = meta.item(entity_id) else {
                continue;
            };
            if item.item_type != FOURCC_TMAP {
                continue;
            }
            let inputs = meta.derivation_inputs(entity_id);
            if inputs.len() == 2 && inputs[0] == primary_id && inputs[1] != primary_id {
                return Some((entity_id, inputs[1]));
            }
        }
    }
    None
}

/// 校验 `tmap` 派生项自身的 `essential` 属性与 `pred`/`rref` 限制,并提取
/// 其几何变换链(`clap`/`irot`/`imir`)。
fn validate_tmap_node(
    meta: &oxideav_heif::Meta,
    tmap_node: &ImageNode,
) -> Result<Vec<TmapTransform>, String> {
    let id = tmap_node.item.id;
    if !meta.references_from(id, &reference::PRED).is_empty() {
        return Err(format!(
            "tmap item {id} carries unsupported 'pred' reference"
        ));
    }
    let unknown_ess = tmap_node.properties.unsupported_essential();
    if !unknown_ess.is_empty() {
        let names: Vec<String> = unknown_ess.iter().map(fourcc_str).collect();
        return Err(format!(
            "tmap item {id} has unsupported essential property: {}",
            names.join(", ")
        ));
    }
    for entry in &tmap_node.properties.entries {
        if matches!(entry.property, Property::Rref(_)) {
            return Err(format!("tmap item {id} carries unsupported 'rref'"));
        }
        if !entry.essential {
            continue;
        }
        let supported = match &entry.property {
            Property::Ispe(_)
            | Property::Pixi(_)
            | Property::PixiExtended(_)
            | Property::Colr(_)
            | Property::Clli(_)
            | Property::Mdcv(_)
            | Property::Clap(_)
            | Property::Irot(_)
            | Property::Imir(_) => true,
            Property::Pasp(p) => p.is_square(),
            _ => false,
        };
        if !supported {
            return Err(format!(
                "tmap item {id} has unsupported essential property '{}'",
                fourcc_str(&entry.property.box_type())
            ));
        }
    }
    let mut transforms = Vec::new();
    for entry in tmap_node.properties.transformative() {
        match &entry.property {
            Property::Clap(c) => transforms.push(TmapTransform::Clap(*c)),
            Property::Irot(r) => transforms.push(TmapTransform::Irot(r.angle & 3)),
            Property::Imir(m) => transforms.push(TmapTransform::Imir(m.axis & 1)),
            Property::Iscl(_) if entry.essential => {
                return Err(format!("tmap item {id} has unsupported essential 'iscl'"));
            }
            _ => {}
        }
    }
    Ok(transforms)
}

#[allow(clippy::too_many_arguments)]
fn try_decode_paired_gain_map(
    file: &HeifFile<&[u8]>,
    meta: &oxideav_heif::Meta,
    tmap_id: u32,
    gain_id: u32,
    is_miaf: bool,
    base_decoded_px: u64,
    max_frame_bytes: usize,
    hdr_headroom_stops: f64,
    terminate: &AtomicBool,
) -> GainMapAttempt {
    if terminate.load(Ordering::Relaxed) {
        return GainMapAttempt::Terminated;
    }
    let tmap_node = match oxideav_heif::derived::build_graph(file, tmap_id) {
        Ok(n) => n,
        Err(e) => return GainMapAttempt::Degraded(format!("tmap {tmap_id} graph failed: {e}")),
    };
    let tmap_transforms = match validate_tmap_node(meta, &tmap_node) {
        Ok(t) => t,
        Err(e) => return GainMapAttempt::Degraded(e),
    };
    let tmap_body = match file.item_data(tmap_id) {
        Ok(b) => b,
        Err(e) => return GainMapAttempt::Degraded(format!("tmap {tmap_id} data failed: {e}")),
    };
    let metadata = match GainMapMetadata::parse_tmap_body(&tmap_body) {
        Ok(m) => m,
        Err(e) => return GainMapAttempt::Degraded(format!("tmap {tmap_id} metadata invalid: {e}")),
    };

    let (tmap_nclx, tmap_icc) = extract_colr(&tmap_node.properties);
    let alt_primaries = tmap_nclx.map(|c| c.primaries);
    if !metadata.use_base_colour_space
        && let Err(e) = resolve_explicit_alt_primaries(alt_primaries, tmap_icc.is_some())
    {
        return GainMapAttempt::Degraded(e);
    }

    // 目标显示器无可用 HDR headroom 或按 ISO 21496-1 公式 3 计算的权重 <= 0:
    // 跳过增益平面 HEVC 解码,直接回退到底图(保留 valid_metadata=true 供
    // 后续显示器 HDR 开启时重解码)。
    if !hdr_headroom_stops.is_finite() || hdr_headroom_stops <= 0.0 {
        return GainMapAttempt::NotNeeded {
            valid_metadata: true,
        };
    }
    let weight = metadata.weight(hdr_headroom_stops);
    if !weight.is_finite() || weight <= 0.0 {
        return GainMapAttempt::NotNeeded {
            valid_metadata: true,
        };
    }

    let gain_node = match oxideav_heif::derived::build_graph(file, gain_id) {
        Ok(n) => n,
        Err(e) => {
            return GainMapAttempt::Degraded(format!("gain item {gain_id} graph failed: {e}"));
        }
    };
    let remaining_px = MAX_DECODE_PIXELS.saturating_sub(base_decoded_px);
    let gain_max_bytes = max_frame_bytes / 2;

    match decode_gain_map_node(
        file,
        meta,
        &gain_node,
        &metadata,
        is_miaf,
        remaining_px,
        gain_max_bytes,
        terminate,
    ) {
        Ok(None) => GainMapAttempt::Terminated,
        Ok(Some((width, height, plane))) => GainMapAttempt::Decoded(HeicGainMap {
            width,
            height,
            plane,
            metadata,
            alt_primaries,
            tmap_transforms,
        }),
        Err(e) => GainMapAttempt::Degraded(e),
    }
}

/// 增益图色彩参数:只决定范围(full/limited)与多通道矩阵;绝不对增益图应用
/// SDR 原色/传输门禁或 HLG/PQ 解释(ISO/IEC 23008-12:2025/Amd 1 §6.6.2.4)。
fn resolve_gain_yuv(
    is_miaf: bool,
    nclx: Option<Cicp>,
    vui: Option<Cicp>,
    is_multichannel: bool,
) -> Result<YuvParams, String> {
    let full_range = match nclx {
        Some(c) => c.full_range,
        None if is_miaf => true,
        None => vui.map(|v| v.full_range).unwrap_or(true),
    };
    if !is_multichannel {
        // 单通道增益语义仅读取 Y 亮度平面,忽略色度矩阵。
        return Ok(YuvParams {
            matrix: YuvMatrix::Bt601,
            full_range,
        });
    }
    let raw_matrix = match nclx {
        Some(c) if c.matrix != 2 => c.matrix,
        Some(_) if !is_miaf => vui.map(|v| v.matrix).filter(|&m| m != 2).unwrap_or(6),
        Some(_) => 6,
        None if is_miaf => 6,
        None => vui.map(|v| v.matrix).filter(|&m| m != 2).unwrap_or(6),
    };
    let matrix = match raw_matrix {
        0 => YuvMatrix::Identity,
        1 => YuvMatrix::Bt709,
        5 | 6 => YuvMatrix::Bt601,
        other => {
            return Err(format!(
                "multichannel gain map matrix {other} is outside the supported set (0/1/5/6)"
            ));
        }
    };
    Ok(YuvParams { matrix, full_range })
}

#[inline(always)]
fn unnormalise_gain_sample(norm: f64, min: f64, max: f64, inv_gamma: f64, unit_gamma: bool) -> f32 {
    let s = norm.clamp(0.0, 1.0);
    let curved = if unit_gamma { s } else { s.powf(inv_gamma) };
    ((max - min) * curved + min) as f32
}

struct GainChannelParams {
    min: f64,
    max: f64,
    inv_gamma: f64,
    unit_gamma: bool,
}

impl GainChannelParams {
    fn from_meta(meta: &GainMapMetadata, ch: usize) -> Self {
        let c = meta.channel(ch);
        let gamma = c.gamma.value();
        Self {
            min: c.gain_map_min.value(),
            max: c.gain_map_max.value(),
            inv_gamma: 1.0 / gamma,
            unit_gamma: (gamma - 1.0).abs() < 1e-12,
        }
    }
}

fn check_gain_buffer_budget(
    w: u32,
    h: u32,
    is_multichannel: bool,
    max_bytes: usize,
) -> Result<(), String> {
    if w == 0 || h == 0 {
        return Err("gain map has zero dimensions".to_string());
    }
    let px = u64::from(w)
        .checked_mul(u64::from(h))
        .ok_or_else(|| "gain map dimensions overflow".to_string())?;
    if px > MAX_DECODE_PIXELS {
        return Err(format!("gain map {w}x{h} exceeds pixel limit"));
    }
    let ch: usize = if is_multichannel { 3 } else { 1 };
    let bytes = usize::try_from(px)
        .ok()
        .and_then(|p| p.checked_mul(ch * 4))
        .ok_or_else(|| "gain map buffer size overflow".to_string())?;
    if bytes > max_bytes {
        return Err("gain map buffer exceeds decode budget".to_string());
    }
    Ok(())
}

/// 将一帧解码后的增益 HEVC 平面按 ISO 21496-1 公式 1 反归一化并直写目标增益平面。
fn convert_frame_into_gain_plane(
    frame: &Frame,
    yuv: YuvParams,
    bit_depth: u8,
    meta: &GainMapMetadata,
    dst: &mut GainPlane,
    (dst_w, dst_h): (u32, u32),
    (dst_x, dst_y): (u32, u32),
) {
    let src_w = frame.widths[0];
    let src_h = frame.heights[0];
    let copy_w = src_w.min(dst_w.saturating_sub(dst_x)) as usize;
    let copy_h = src_h.min(dst_h.saturating_sub(dst_y)) as usize;
    if copy_w == 0 || copy_h == 0 {
        return;
    }

    let coeffs = YuvCoeffs::new(yuv, bit_depth);
    let y_plane = &frame.planes[0];
    let y_stride = src_w as usize;
    let dst_w_us = dst_w as usize;
    let dst_x_us = dst_x as usize;
    let dst_y_us = dst_y as usize;

    match dst {
        GainPlane::Mono(out) => {
            // 单通道增益语义:只读取亮度平面 Y(即使码流以 4:2:0 存储,绝不套用色度/HLG)。
            let p0 = GainChannelParams::from_meta(meta, 0);
            for y in 0..copy_h {
                let y_row = y * y_stride;
                let d_row = (dst_y_us + y) * dst_w_us + dst_x_us;
                for x in 0..copy_w {
                    let norm = (f64::from(y_plane[y_row + x]) - coeffs.y_off) / coeffs.y_scale;
                    out[d_row + x] =
                        unnormalise_gain_sample(norm, p0.min, p0.max, p0.inv_gamma, p0.unit_gamma);
                }
            }
        }
        GainPlane::Rgb(out) => {
            let p = [
                GainChannelParams::from_meta(meta, 0),
                GainChannelParams::from_meta(meta, 1),
                GainChannelParams::from_meta(meta, 2),
            ];
            let mono = frame.chroma_format == 0;
            let (sx, sy) = match frame.chroma_format {
                1 => (1usize, 1usize),
                2 => (1usize, 0usize),
                _ => (0usize, 0usize),
            };
            let cb_plane = &frame.planes[1];
            let cr_plane = &frame.planes[2];
            let c_stride = frame.widths[1] as usize;
            for y in 0..copy_h {
                let y_row = y * y_stride;
                let d_row = ((dst_y_us + y) * dst_w_us + dst_x_us) * 3;
                if mono {
                    for x in 0..copy_w {
                        let norm = (f64::from(y_plane[y_row + x]) - coeffs.y_off) / coeffs.y_scale;
                        let o = d_row + x * 3;
                        for c in 0..3 {
                            out[o + c] = unnormalise_gain_sample(
                                norm,
                                p[c].min,
                                p[c].max,
                                p[c].inv_gamma,
                                p[c].unit_gamma,
                            );
                        }
                    }
                } else {
                    let c_row = (y >> sy) * c_stride;
                    for x in 0..copy_w {
                        let cx = x >> sx;
                        let rgb = coeffs.ycbcr_to_rgb_norm(
                            f64::from(y_plane[y_row + x]),
                            f64::from(cb_plane[c_row + cx]),
                            f64::from(cr_plane[c_row + cx]),
                        );
                        let o = d_row + x * 3;
                        for c in 0..3 {
                            out[o + c] = unnormalise_gain_sample(
                                rgb[c],
                                p[c].min,
                                p[c].max,
                                p[c].inv_gamma,
                                p[c].unit_gamma,
                            );
                        }
                    }
                }
            }
        }
    }
}

fn blit_gain_rect(
    src: &GainPlane,
    (src_w, src_h): (u32, u32),
    dst: &mut GainPlane,
    (dst_w, dst_h): (u32, u32),
    (dst_x, dst_y): (u32, u32),
) {
    let copy_w = src_w.min(dst_w.saturating_sub(dst_x)) as usize;
    let copy_h = src_h.min(dst_h.saturating_sub(dst_y)) as usize;
    if copy_w == 0 || copy_h == 0 {
        return;
    }
    let (s, d, ch) = match (src, dst) {
        (GainPlane::Mono(s), GainPlane::Mono(d)) => (s.as_slice(), d.as_mut_slice(), 1usize),
        (GainPlane::Rgb(s), GainPlane::Rgb(d)) => (s.as_slice(), d.as_mut_slice(), 3usize),
        _ => unreachable!("gain tile and canvas share the same GainPlane variant"),
    };
    for y in 0..copy_h {
        let s_off = y * (src_w as usize) * ch;
        let d_off = ((dst_y as usize + y) * (dst_w as usize) + dst_x as usize) * ch;
        d[d_off..d_off + copy_w * ch].copy_from_slice(&s[s_off..s_off + copy_w * ch]);
    }
}

fn apply_gain_transforms(
    plane: &mut GainPlane,
    mut w: u32,
    mut h: u32,
    props: &oxideav_heif::ItemProperties,
) -> Result<(u32, u32), String> {
    for entry in props.transformative() {
        match &entry.property {
            Property::Clap(clap) => {
                let rect = clap
                    .resolve(w, h)
                    .map_err(|e| format!("gain map clap invalid: {e}"))?;
                match plane {
                    GainPlane::Mono(buf) => {
                        *buf = crop_interleaved(
                            buf,
                            w as usize,
                            1,
                            rect.x as usize,
                            rect.y as usize,
                            rect.width as usize,
                            rect.height as usize,
                        );
                    }
                    GainPlane::Rgb(buf) => {
                        *buf = crop_interleaved(
                            buf,
                            w as usize,
                            3,
                            rect.x as usize,
                            rect.y as usize,
                            rect.width as usize,
                            rect.height as usize,
                        );
                    }
                }
                w = rect.width;
                h = rect.height;
            }
            Property::Irot(irot) => {
                let angle = irot.angle & 3;
                if angle != 0 {
                    let (ow, oh) = if (angle & 1) == 1 { (h, w) } else { (w, h) };
                    match plane {
                        GainPlane::Mono(buf) => {
                            *buf = rotate_interleaved(buf, w as usize, h as usize, 1, angle);
                        }
                        GainPlane::Rgb(buf) => {
                            *buf = rotate_interleaved(buf, w as usize, h as usize, 3, angle);
                        }
                    }
                    w = ow;
                    h = oh;
                }
            }
            Property::Imir(imir) => {
                let axis = imir.axis & 1;
                match plane {
                    GainPlane::Mono(buf) => {
                        mirror_interleaved(buf, w as usize, h as usize, 1, axis);
                    }
                    GainPlane::Rgb(buf) => {
                        mirror_interleaved(buf, w as usize, h as usize, 3, axis);
                    }
                }
            }
            Property::Iscl(_) if entry.essential => {
                return Err("gain map essential 'iscl' is not supported".to_string());
            }
            _ => {}
        }
    }
    Ok((w, h))
}

#[allow(clippy::too_many_arguments)]
fn decode_gain_map_node(
    file: &HeifFile<&[u8]>,
    meta: &oxideav_heif::Meta,
    node: &ImageNode,
    gm_meta: &GainMapMetadata,
    is_miaf: bool,
    remaining_px: u64,
    max_bytes: usize,
    terminate: &AtomicBool,
) -> Result<Option<(u32, u32, GainPlane)>, String> {
    match &node.kind {
        ImageKind::Coded(FOURCC_HVC1) => decode_gain_standalone_hvc1(
            file,
            meta,
            node,
            gm_meta,
            is_miaf,
            remaining_px,
            max_bytes,
            terminate,
        ),
        ImageKind::Grid(grid) => decode_gain_grid_hvc1(
            file,
            meta,
            node,
            *grid,
            gm_meta,
            is_miaf,
            remaining_px,
            max_bytes,
            terminate,
        ),
        ImageKind::Coded(fourcc) => Err(format!(
            "gain map coded item type '{}' is not supported",
            fourcc_str(fourcc)
        )),
        _ => Err(format!(
            "gain map item type '{}' is not supported",
            fourcc_str(&node.item.item_type)
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_gain_standalone_hvc1(
    file: &HeifFile<&[u8]>,
    meta: &oxideav_heif::Meta,
    node: &ImageNode,
    gm_meta: &GainMapMetadata,
    is_miaf: bool,
    remaining_px: u64,
    max_bytes: usize,
    terminate: &AtomicBool,
) -> Result<Option<(u32, u32, GainPlane)>, String> {
    validate_node_properties(meta, node)?;
    let hvcc = node
        .properties
        .hvcc()
        .ok_or_else(|| format!("gain map item {} is missing hvcC", node.item.id))?;
    let (iw, ih) = node
        .ispe()
        .ok_or_else(|| format!("gain map item {} is missing ispe", node.item.id))?;
    if u64::from(iw).saturating_mul(u64::from(ih)) > remaining_px {
        return Err("gain map exceeds remaining pixel work budget".to_string());
    }
    check_gain_buffer_budget(iw, ih, gm_meta.is_multichannel, max_bytes)?;
    let (ow, oh) = predict_transformed_size(iw, ih, &node.properties)?;
    check_gain_buffer_budget(ow, oh, gm_meta.is_multichannel, max_bytes)?;

    let (nclx, _) = extract_colr(&node.properties);
    let vui = parse_sps_vui(hvcc);
    let yuv = resolve_gain_yuv(is_miaf, nclx, vui, gm_meta.is_multichannel)?;

    if terminate.load(Ordering::Relaxed) {
        return Ok(None);
    }

    let payload = file
        .item_data(node.item.id)
        .map_err(|e| format!("gain map item {} data failed: {e}", node.item.id))?;
    let annex_b = build_annex_b(hvcc, &payload)?;
    let frame = heifer_hevc_dec::decode_picture(&annex_b, decode_options())
        .map_err(|e| format!("gain map HEVC decode failed: {e}"))?;

    if terminate.load(Ordering::Relaxed) {
        return Ok(None);
    }

    let (w, h, depth) = validate_decoded_frame(&frame, yuv.matrix)?;
    if u64::from(w).saturating_mul(u64::from(h)) > remaining_px {
        return Err("decoded gain map exceeds remaining pixel work budget".to_string());
    }
    check_gain_buffer_budget(w, h, gm_meta.is_multichannel, max_bytes)?;
    let (out_w, out_h) = predict_transformed_size(w, h, &node.properties)?;
    check_gain_buffer_budget(out_w, out_h, gm_meta.is_multichannel, max_bytes)?;

    let px = (w as usize) * (h as usize);
    let mut plane = if gm_meta.is_multichannel {
        GainPlane::Rgb(vec![0.0f32; px * 3])
    } else {
        GainPlane::Mono(vec![0.0f32; px])
    };
    convert_frame_into_gain_plane(&frame, yuv, depth, gm_meta, &mut plane, (w, h), (0, 0));
    drop(frame);

    let (final_w, final_h) = apply_gain_transforms(&mut plane, w, h, &node.properties)?;
    debug_assert_eq!((final_w, final_h), (out_w, out_h));
    Ok(Some((final_w, final_h, plane)))
}

#[allow(clippy::too_many_arguments)]
fn decode_gain_grid_hvc1(
    file: &HeifFile<&[u8]>,
    meta: &oxideav_heif::Meta,
    node: &ImageNode,
    grid: GridDescriptor,
    gm_meta: &GainMapMetadata,
    is_miaf: bool,
    remaining_px: u64,
    max_bytes: usize,
    terminate: &AtomicBool,
) -> Result<Option<(u32, u32, GainPlane)>, String> {
    validate_node_properties(meta, node)?;
    let rows = u32::from(grid.rows);
    let cols = u32::from(grid.columns);
    let expected_tiles = grid.tile_count();
    if expected_tiles == 0 || node.inputs.len() != expected_tiles {
        return Err(format!(
            "gain map grid declares {}x{} tiles but has {} inputs",
            grid.rows,
            grid.columns,
            node.inputs.len()
        ));
    }

    let mut header_tile_px: u64 = 0;
    let mut declared_tile_out: Option<(u32, u32)> = None;
    for tile in &node.inputs {
        if !matches!(tile.kind, ImageKind::Coded(FOURCC_HVC1)) {
            return Err(format!("gain map grid tile {} is not hvc1", tile.item.id));
        }
        validate_node_properties(meta, tile)?;
        let _hvcc = tile
            .properties
            .hvcc()
            .ok_or_else(|| format!("gain map grid tile {} is missing hvcC", tile.item.id))?;
        let (tw, th) = tile
            .ispe()
            .ok_or_else(|| format!("gain map grid tile {} is missing ispe", tile.item.id))?;
        let tpx = u64::from(tw)
            .checked_mul(u64::from(th))
            .ok_or_else(|| "gain map grid tile area overflow".to_string())?;
        header_tile_px = header_tile_px
            .checked_add(tpx)
            .ok_or_else(|| "gain map grid pixel work overflow".to_string())?;
        if header_tile_px > remaining_px {
            return Err("gain map grid exceeds remaining pixel work budget".to_string());
        }
        let (otw, oth) = predict_transformed_size(tw, th, &tile.properties)?;
        match declared_tile_out {
            None => declared_tile_out = Some((otw, oth)),
            Some(prev) if prev != (otw, oth) => {
                return Err(format!(
                    "gain map grid tile {} size {}x{} disagrees with {}x{}",
                    tile.item.id, otw, oth, prev.0, prev.1
                ));
            }
            Some(_) => {}
        }
    }

    if let Some((otw, oth)) = declared_tile_out {
        let cover_w = u64::from(otw) * u64::from(cols);
        let cover_h = u64::from(oth) * u64::from(rows);
        if cover_w < u64::from(grid.output_width) || cover_h < u64::from(grid.output_height) {
            return Err("gain map grid tiles do not cover output size".to_string());
        }
    }

    let out_w = grid.output_width;
    let out_h = grid.output_height;
    check_gain_buffer_budget(out_w, out_h, gm_meta.is_multichannel, max_bytes)?;
    let (pred_root_w, pred_root_h) = predict_transformed_size(out_w, out_h, &node.properties)?;
    check_gain_buffer_budget(pred_root_w, pred_root_h, gm_meta.is_multichannel, max_bytes)?;

    let (root_nclx, _) = extract_colr(&node.properties);
    let (first_nclx, _) = extract_colr(&node.inputs[0].properties);
    let nclx = root_nclx.or(first_nclx);
    let first_hvcc = node.inputs[0]
        .properties
        .hvcc()
        .ok_or_else(|| "gain map grid first tile missing hvcC".to_string())?;
    let first_vui = parse_sps_vui(first_hvcc);
    let yuv = resolve_gain_yuv(is_miaf, nclx, first_vui, gm_meta.is_multichannel)?;

    let px_count = (out_w as usize) * (out_h as usize);
    let mut canvas = if gm_meta.is_multichannel {
        GainPlane::Rgb(vec![0.0f32; px_count * 3])
    } else {
        GainPlane::Mono(vec![0.0f32; px_count])
    };
    let mut actual_decoded_px: u64 = 0;
    let mut tile_dims: Option<(u32, u32)> = None;

    for (idx, tile) in node.inputs.iter().enumerate() {
        if terminate.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let hvcc = tile
            .properties
            .hvcc()
            .ok_or_else(|| format!("gain map grid tile {} missing hvcC", tile.item.id))?;
        let payload = file
            .item_data(tile.item.id)
            .map_err(|e| format!("gain map grid tile {} data failed: {e}", tile.item.id))?;
        let annex_b = build_annex_b(hvcc, &payload)?;
        let frame = heifer_hevc_dec::decode_picture(&annex_b, decode_options())
            .map_err(|e| format!("gain map grid tile {} decode failed: {e}", tile.item.id))?;

        let (fw, fh, depth) = validate_decoded_frame(&frame, yuv.matrix)?;
        let tpx = u64::from(fw)
            .checked_mul(u64::from(fh))
            .ok_or_else(|| "gain map decoded tile area overflow".to_string())?;
        actual_decoded_px = actual_decoded_px
            .checked_add(tpx)
            .ok_or_else(|| "gain map decoded pixel total overflow".to_string())?;
        if actual_decoded_px > remaining_px {
            return Err("gain map grid actual work exceeds remaining pixel budget".to_string());
        }

        let has_tile_transforms = tile.properties.transformative().next().is_some();
        let (eff_tw, eff_th) = if has_tile_transforms {
            predict_transformed_size(fw, fh, &tile.properties)?
        } else {
            (fw, fh)
        };
        match tile_dims {
            None => {
                if u64::from(eff_tw) * u64::from(cols) < u64::from(out_w)
                    || u64::from(eff_th) * u64::from(rows) < u64::from(out_h)
                {
                    return Err("gain map grid actual tiles do not cover output size".to_string());
                }
                tile_dims = Some((eff_tw, eff_th));
            }
            Some(prev) if prev != (eff_tw, eff_th) => {
                return Err(format!(
                    "gain map grid tile {} actual size {}x{} disagrees with {}x{}",
                    tile.item.id, eff_tw, eff_th, prev.0, prev.1
                ));
            }
            Some(_) => {}
        }

        let row = (idx as u32) / cols;
        let col = (idx as u32) % cols;
        let dst_x = col * eff_tw;
        let dst_y = row * eff_th;
        if dst_x < out_w && dst_y < out_h {
            if !has_tile_transforms {
                convert_frame_into_gain_plane(
                    &frame,
                    yuv,
                    depth,
                    gm_meta,
                    &mut canvas,
                    (out_w, out_h),
                    (dst_x, dst_y),
                );
            } else {
                let t_px = (fw as usize) * (fh as usize);
                let mut tile_plane = if gm_meta.is_multichannel {
                    GainPlane::Rgb(vec![0.0f32; t_px * 3])
                } else {
                    GainPlane::Mono(vec![0.0f32; t_px])
                };
                convert_frame_into_gain_plane(
                    &frame,
                    yuv,
                    depth,
                    gm_meta,
                    &mut tile_plane,
                    (fw, fh),
                    (0, 0),
                );
                let (tw, th) = apply_gain_transforms(&mut tile_plane, fw, fh, &tile.properties)?;
                debug_assert_eq!((tw, th), (eff_tw, eff_th));
                blit_gain_rect(
                    &tile_plane,
                    (tw, th),
                    &mut canvas,
                    (out_w, out_h),
                    (dst_x, dst_y),
                );
            }
        }
        drop(frame);
    }

    if terminate.load(Ordering::Relaxed) {
        return Ok(None);
    }

    let (final_w, final_h) = apply_gain_transforms(&mut canvas, out_w, out_h, &node.properties)?;
    debug_assert_eq!((final_w, final_h), (pred_root_w, pred_root_h));
    Ok(Some((final_w, final_h, canvas)))
}

/// 增益图合成的底图输入布局(线性化前)。
pub(crate) enum BaseLinearInput<'a> {
    /// 8-bit RGBA(不透明,无外域 ICC)。
    Rgba8(&'a [u8]),
    /// 16-bit 满量程 RGB(10/12-bit 深源,无外域 ICC)。
    Rgb16(&'a [u16]),
    /// 16-bit 满量程 BGR(经 WCS `Transform::apply_bgr16` 落入 Display-P3-D65 或 sRGB)。
    Bgr16(&'a [u16]),
}

/// H.273 Table 2 原色色度坐标 `[R, G, B, W]`(支持 BT.709/sRGB, BT.470BG,
/// SMPTE 170M, BT.2020, Display P3 D65)。
fn h273_primaries_xy(primaries: u16) -> Result<[(f64, f64); 4], String> {
    const D65: (f64, f64) = (0.3127, 0.3290);
    Ok(match primaries {
        1 | 2 => [(0.64, 0.33), (0.30, 0.60), (0.15, 0.06), D65],
        5 => [(0.64, 0.33), (0.29, 0.60), (0.15, 0.06), D65],
        6 => [(0.63, 0.34), (0.31, 0.595), (0.155, 0.07), D65],
        9 => [(0.708, 0.292), (0.170, 0.797), (0.131, 0.046), D65],
        12 => [(0.680, 0.320), (0.265, 0.690), (0.150, 0.060), D65],
        other => {
            return Err(format!(
                "unsupported colour_primaries {other} for ISO 21496-1 gain map"
            ));
        }
    })
}

fn mat3_mul(a: &[[f64; 3]; 3], b: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut out = [[0.0f64; 3]; 3];
    for (i, row) in out.iter_mut().enumerate() {
        for (j, cell) in row.iter_mut().enumerate() {
            *cell = a[i][0] * b[0][j] + a[i][1] * b[1][j] + a[i][2] * b[2][j];
        }
    }
    out
}

fn mat3_inv(m: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    let c = |r: usize, ci: usize| -> f64 {
        let (r1, r2) = ((r + 1) % 3, (r + 2) % 3);
        let (c1, c2) = ((ci + 1) % 3, (ci + 2) % 3);
        m[r1][c1] * m[r2][c2] - m[r1][c2] * m[r2][c1]
    };
    let mut inv = [[0.0f64; 3]; 3];
    for (i, row) in inv.iter_mut().enumerate() {
        for (j, cell) in row.iter_mut().enumerate() {
            *cell = c(j, i) / det;
        }
    }
    inv
}

fn rgb_to_xyz_matrix(primaries: u16) -> Result<[[f64; 3]; 3], String> {
    let [r, g, b, w] = h273_primaries_xy(primaries)?;
    let to_xyz = |(x, y): (f64, f64)| [x / y, 1.0, (1.0 - x - y) / y];
    let (cr, cg, cb, cw) = (to_xyz(r), to_xyz(g), to_xyz(b), to_xyz(w));
    let p = [
        [cr[0], cg[0], cb[0]],
        [cr[1], cg[1], cb[1]],
        [cr[2], cg[2], cb[2]],
    ];
    let inv = mat3_inv(&p);
    let s = [
        inv[0][0] * cw[0] + inv[0][1] * cw[1] + inv[0][2] * cw[2],
        inv[1][0] * cw[0] + inv[1][1] * cw[1] + inv[1][2] * cw[2],
        inv[2][0] * cw[0] + inv[2][1] * cw[1] + inv[2][2] * cw[2],
    ];
    Ok([
        [cr[0] * s[0], cg[0] * s[1], cb[0] * s[2]],
        [cr[1] * s[0], cg[1] * s[1], cb[1] * s[2]],
        [cr[2] * s[0], cg[2] * s[1], cb[2] * s[2]],
    ])
}

/// 当 ISO 21496-1 `tmap` 声明 `use_base_colour_space == false` 时,必须从
/// `tmap` 自身的 `colr(nclx)` 获得明确且受支持的目标原色(禁止缺省回填底图
/// 原色、禁止把 `primaries == 2` 当作 BT.709、禁止在仅带 `colr(prof)` ICC
/// 无可用 `nclx` 时猜色)。
fn resolve_explicit_alt_primaries(
    alt_primaries: Option<u16>,
    tmap_has_icc: bool,
) -> Result<u16, String> {
    let Some(p) = alt_primaries else {
        if tmap_has_icc {
            return Err(
                "tmap use_base_colour_space=false carries only ICC without explicit colr(nclx) primaries — refusing to guess"
                    .to_string(),
            );
        }
        return Err(
            "tmap use_base_colour_space=false is missing explicit colr(nclx) primaries — refusing to guess"
                .to_string(),
        );
    };
    if p == 2 {
        return Err(
            "tmap use_base_colour_space=false has unspecified colour_primaries (2) — refusing to guess"
                .to_string(),
        );
    }
    let _ = h273_primaries_xy(p)?;
    Ok(p)
}

/// 线性 RGB 原色转换矩阵(`from → to`),相等时校验原色合法后返回 `None`(跳过矩阵乘)。
pub(crate) fn primaries_matrix(from: u16, to: u16) -> Result<Option<[[f64; 3]; 3]>, String> {
    let norm = |p: u16| if p == 2 { 1 } else { p };
    let (f, t) = (norm(from), norm(to));
    if f == t {
        let _ = h273_primaries_xy(f)?;
        return Ok(None);
    }
    if f == 12 && t == 1 {
        return Ok(Some(*crate::pixels::p3_to_709_matrix()));
    }
    let m_from = rgb_to_xyz_matrix(f)?;
    let m_to = rgb_to_xyz_matrix(t)?;
    Ok(Some(mat3_mul(&mat3_inv(&m_to), &m_from)))
}

#[inline(always)]
fn apply_mat3(m: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

/// 将 SDR 底图与已反归一化的 ISO 21496-1 增益平面在线性光中合成为
/// 未钳位线性 BT.709/scRGB FP16 半精度像素(`1.0` = SDR 参考白,
/// `> 1.0` = HDR 高光, `< 0.0` = 超 BT.709 宽色域, Alpha = `F16_OPAQUE`)。
///
/// 严格遵循 ISO 21496-1 §6:
/// 1. 权重 `W = meta.weight(h_target)`(公式 3,自适应当前显示器可用 HDR headroom);
/// 2. 在 log₂ 域按像素中心双线性重采样增益图(§6.2.2);
/// 3. 底图按真实 EOTF 线性化,必要时转入应用原色空间(`use_base_colour_space` 或 `alt_primaries`);
/// 4. 逐通道应用公式 2:`L_alt = (L_base + k_base) * 2^(W * G) - k_alt`(不提前钳位);
/// 5. 经精确 3×3 色度矩阵转入线性 BT.709/scRGB 并编码为有限 IEEE 754 binary16;
/// 6. 若 `tmap` 项自身带有 `clap`/`irot`/`imir`,按 `ipma` 关联序应用到输出。
pub(crate) fn apply_iso21496_gain_map_to_scrgb_f16(
    base_w: u32,
    base_h: u32,
    base: BaseLinearInput<'_>,
    base_primaries: u16,
    base_transfer: u16,
    gain: &HeicGainMap,
    h_target: f64,
) -> Result<(u32, u32, Vec<u16>), String> {
    if base_w == 0 || base_h == 0 || gain.width == 0 || gain.height == 0 {
        return Err("zero dimensions in gain map application".to_string());
    }
    let w_gain = gain.metadata.weight(h_target);
    if !w_gain.is_finite() || w_gain <= 0.0 {
        return Err("non-positive gain map weight".to_string());
    }

    let app_primaries = if gain.metadata.use_base_colour_space {
        base_primaries
    } else {
        resolve_explicit_alt_primaries(gain.alt_primaries, false)?
    };
    let base_to_app = primaries_matrix(base_primaries, app_primaries)?;
    let app_to_709 = primaries_matrix(app_primaries, 1)?;

    // 校验 H.273 传输特性并预计算线性化查表(避免 12 MP 图像 3700 万次 powf)。
    let _ = transfer_to_linear(0.5, base_transfer)
        .map_err(|e| format!("base transfer {base_transfer} unsupported: {e}"))?;
    let lut8: Option<[f64; 256]> = match base {
        BaseLinearInput::Rgba8(_) => {
            let mut lut = [0.0f64; 256];
            for (i, slot) in lut.iter_mut().enumerate() {
                *slot = transfer_to_linear(i as f64 / 255.0, base_transfer)
                    .map_err(|e| format!("base transfer LUT failed: {e}"))?;
            }
            Some(lut)
        }
        _ => None,
    };
    let lut16: Option<Vec<f64>> = match base {
        BaseLinearInput::Rgb16(_) | BaseLinearInput::Bgr16(_) => {
            let mut lut = vec![0.0f64; 65536];
            for (i, slot) in lut.iter_mut().enumerate() {
                *slot = transfer_to_linear(i as f64 / 65535.0, base_transfer)
                    .map_err(|e| format!("base transfer LUT failed: {e}"))?;
            }
            Some(lut)
        }
        _ => None,
    };

    let k_base = [
        gain.metadata.channel(0).base_offset.value(),
        gain.metadata.channel(1).base_offset.value(),
        gain.metadata.channel(2).base_offset.value(),
    ];
    let k_alt = [
        gain.metadata.channel(0).alternate_offset.value(),
        gain.metadata.channel(1).alternate_offset.value(),
        gain.metadata.channel(2).alternate_offset.value(),
    ];

    let bw = base_w as usize;
    let bh = base_h as usize;
    let gw = gain.width as usize;
    let gh = gain.height as usize;
    let same_size = bw == gw && bh == gh;

    // 预计算水平双线性采样索引与权重(§6.2.2 像素中心对齐)。
    let x_lut: Vec<(usize, usize, f64)> = if same_size {
        Vec::new()
    } else {
        let scale_x = gw as f64 / bw as f64;
        let max_gx = (gw - 1) as f64;
        (0..bw)
            .map(|x| {
                let sx = ((x as f64 + 0.5) * scale_x - 0.5).clamp(0.0, max_gx);
                let x0 = sx.floor() as usize;
                let x1 = (x0 + 1).min(gw - 1);
                (x0, x1, sx - x0 as f64)
            })
            .collect()
    };

    let mut halves = vec![0u16; bw * bh * 4];
    let scale_y = gh as f64 / bh as f64;
    let max_gy = (gh - 1) as f64;

    for y in 0..bh {
        let (y0, y1, fy) = if same_size {
            (y, y, 0.0)
        } else {
            let sy = ((y as f64 + 0.5) * scale_y - 0.5).clamp(0.0, max_gy);
            let y0 = sy.floor() as usize;
            let y1 = (y0 + 1).min(gh - 1);
            (y0, y1, sy - y0 as f64)
        };
        let row_out = &mut halves[y * bw * 4..(y + 1) * bw * 4];

        for x in 0..bw {
            let px_idx = y * bw + x;
            let lin_base = match base {
                BaseLinearInput::Rgba8(buf) => {
                    let lut = lut8.as_ref().expect("lut8 initialized");
                    let o = px_idx * 4;
                    [
                        lut[usize::from(buf[o])],
                        lut[usize::from(buf[o + 1])],
                        lut[usize::from(buf[o + 2])],
                    ]
                }
                BaseLinearInput::Rgb16(buf) => {
                    let lut = lut16.as_ref().expect("lut16 initialized");
                    let o = px_idx * 3;
                    [
                        lut[usize::from(buf[o])],
                        lut[usize::from(buf[o + 1])],
                        lut[usize::from(buf[o + 2])],
                    ]
                }
                BaseLinearInput::Bgr16(buf) => {
                    let lut = lut16.as_ref().expect("lut16 initialized");
                    let o = px_idx * 3;
                    [
                        lut[usize::from(buf[o + 2])], // R
                        lut[usize::from(buf[o + 1])], // G
                        lut[usize::from(buf[o])],     // B
                    ]
                }
            };

            let app = match &base_to_app {
                Some(m) => apply_mat3(m, lin_base),
                None => lin_base,
            };

            let alt = match &gain.plane {
                GainPlane::Mono(gbuf) => {
                    let g = if same_size {
                        f64::from(gbuf[y0 * gw + x])
                    } else {
                        let (x0, x1, fx) = x_lut[x];
                        let g00 = f64::from(gbuf[y0 * gw + x0]);
                        let g10 = f64::from(gbuf[y0 * gw + x1]);
                        let g01 = f64::from(gbuf[y1 * gw + x0]);
                        let g11 = f64::from(gbuf[y1 * gw + x1]);
                        let top = g00 + (g10 - g00) * fx;
                        let bot = g01 + (g11 - g01) * fx;
                        top + (bot - top) * fy
                    };
                    let mul = (w_gain * g).exp2();
                    [
                        (app[0] + k_base[0]) * mul - k_alt[0],
                        (app[1] + k_base[1]) * mul - k_alt[1],
                        (app[2] + k_base[2]) * mul - k_alt[2],
                    ]
                }
                GainPlane::Rgb(gbuf) => {
                    let mut out_c = [0.0f64; 3];
                    for c in 0..3 {
                        let g = if same_size {
                            f64::from(gbuf[(y0 * gw + x) * 3 + c])
                        } else {
                            let (x0, x1, fx) = x_lut[x];
                            let g00 = f64::from(gbuf[(y0 * gw + x0) * 3 + c]);
                            let g10 = f64::from(gbuf[(y0 * gw + x1) * 3 + c]);
                            let g01 = f64::from(gbuf[(y1 * gw + x0) * 3 + c]);
                            let g11 = f64::from(gbuf[(y1 * gw + x1) * 3 + c]);
                            let top = g00 + (g10 - g00) * fx;
                            let bot = g01 + (g11 - g01) * fx;
                            top + (bot - top) * fy
                        };
                        out_c[c] = (app[c] + k_base[c]) * (w_gain * g).exp2() - k_alt[c];
                    }
                    out_c
                }
            };

            let scrgb = match &app_to_709 {
                Some(m) => apply_mat3(m, alt),
                None => alt,
            };
            let o = x * 4;
            row_out[o] = crate::pixels::f32_to_f16_bits(scrgb[0].clamp(-65504.0, 65504.0) as f32);
            row_out[o + 1] =
                crate::pixels::f32_to_f16_bits(scrgb[1].clamp(-65504.0, 65504.0) as f32);
            row_out[o + 2] =
                crate::pixels::f32_to_f16_bits(scrgb[2].clamp(-65504.0, 65504.0) as f32);
            row_out[o + 3] = crate::pixels::F16_OPAQUE;
        }
    }

    let mut out_w = base_w;
    let mut out_h = base_h;
    for tr in &gain.tmap_transforms {
        match *tr {
            TmapTransform::Clap(clap) => {
                let rect = clap
                    .resolve(out_w, out_h)
                    .map_err(|e| format!("tmap clap invalid: {e}"))?;
                halves = crop_interleaved(
                    &halves,
                    out_w as usize,
                    4,
                    rect.x as usize,
                    rect.y as usize,
                    rect.width as usize,
                    rect.height as usize,
                );
                out_w = rect.width;
                out_h = rect.height;
            }
            TmapTransform::Irot(angle) => {
                let angle = angle & 3;
                if angle != 0 {
                    let (nw, nh) = if (angle & 1) == 1 {
                        (out_h, out_w)
                    } else {
                        (out_w, out_h)
                    };
                    halves = rotate_interleaved(&halves, out_w as usize, out_h as usize, 4, angle);
                    out_w = nw;
                    out_h = nh;
                }
            }
            TmapTransform::Imir(axis) => {
                mirror_interleaved(&mut halves, out_w as usize, out_h as usize, 4, axis & 1);
            }
        }
    }

    Ok((out_w, out_h, halves))
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxideav_heif::props::{Clap, Imir, Irot, ItemProperties, PropertyEntry};

    fn ftyp(major: &[u8; 4], compat: &[&[u8; 4]]) -> Vec<u8> {
        let mut v = Vec::new();
        let size = 16 + 4 * compat.len();
        v.extend_from_slice(&(size as u32).to_be_bytes());
        v.extend_from_slice(b"ftyp");
        v.extend_from_slice(major);
        v.extend_from_slice(&[0, 0, 0, 0]);
        for c in compat {
            v.extend_from_slice(*c);
        }
        v
    }

    // ---- 1. 512 B 候选嗅探 + 与 AVIF 互斥 ----

    #[test]
    fn sniff_candidate_admits_heif_brands_and_defers_avif_brands() {
        // HEIC/HEIF 典型与中立 mif1/msf1/mif2 候选均入 HEIC 分流入口。
        assert!(sniff_candidate(&ftyp(b"heic", &[b"mif1", b"miaf"])));
        assert!(sniff_candidate(&ftyp(b"heix", &[b"mif1", b"miaf"])));
        assert!(sniff_candidate(&ftyp(b"mif1", &[b"heic"])));
        assert!(sniff_candidate(&ftyp(b"mif1", &[b"miaf"])));
        assert!(sniff_candidate(&ftyp(b"mif2", &[b"mif2", b"mif1"])));
        assert!(sniff_candidate(&ftyp(
            b"msf1",
            &[b"msf1", b"hevc", b"heic", b"mif1"]
        )));
        // 含 avif/avis/avio 的流由 avif::sniff 优先接走,不入 HEIC 候选。
        assert!(!sniff_candidate(&ftyp(b"avif", &[b"mif1", b"miaf"])));
        assert!(!sniff_candidate(&ftyp(b"mif1", &[b"miaf", b"avif"])));
        assert!(!sniff_candidate(&ftyp(b"avis", &[b"msf1", b"mif1"])));
        assert!(!sniff_candidate(&ftyp(b"avio", &[])));
        // 非 HEIF(MP4/QuickTime/PNG/短头)全部 fail-closed。
        assert!(!sniff_candidate(&ftyp(b"isom", &[b"mp42"])));
        assert!(!sniff_candidate(&ftyp(b"qt  ", &[])));
        assert!(!sniff_candidate(b""));
        assert!(!sniff_candidate(b"\0\0\0\x10ftypheic")); // 15 字节短头
        assert!(!sniff_candidate(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0"));
    }

    // ---- 2. 双轴色彩策略:MIAF vs 一般 HEIF + ICC / 无 ICC ----

    #[test]
    fn miaf_without_nclx_uses_miaf_full_bt601_even_over_vui() {
        // ISO/IEC 23000-22 Amd 2 §7.3.6.4:MIAF 缺容器 CICP 时按
        // primaries=1/transfer=13/matrix=6/Full,优先于 VUI。
        let vui = Some(Cicp {
            primaries: 12,
            transfer: 1,
            matrix: 1,
            full_range: false,
        });
        let p = resolve_color(true, None, vui, true).unwrap();
        assert_eq!(p.matrix, YuvMatrix::Bt601);
        assert!(p.full_range);
    }

    #[test]
    fn general_heif_without_nclx_falls_back_to_vui_then_limited_bt601() {
        // 一般 HEIF(如 HMD_Nokia_8.3_5G.heif):无 nclx 时走 VUI(Limited / matrix 6 / cp 5 / tc 6)。
        let hmd_vui = Some(Cicp {
            primaries: 5,
            transfer: 6,
            matrix: 6,
            full_range: false,
        });
        let p = resolve_color(false, None, hmd_vui, false).unwrap();
        assert_eq!(p.matrix, YuvMatrix::Bt601);
        assert!(!p.full_range);

        // matrix 5 与 6 同系数(BT.470BG ≡ BT.601)。
        let m5_vui = Some(Cicp {
            primaries: 5,
            transfer: 6,
            matrix: 5,
            full_range: false,
        });
        assert_eq!(
            resolve_color(false, None, m5_vui, false).unwrap().matrix,
            YuvMatrix::Bt601
        );

        // 无 nclx 且无 VUI(如 C001):一般 HEIF 落 H.265 默认 Limited / BT.601。
        let p = resolve_color(false, None, None, false).unwrap();
        assert_eq!(p.matrix, YuvMatrix::Bt601);
        assert!(!p.full_range);
    }

    #[test]
    fn embedded_icc_bypasses_primaries_and_transfer_gate_but_not_matrix_gate() {
        // iPhone Display P3 ICC + VUI (12/1/6/Full) 或 meadow nclx (1/1/1/Full) + ICC:放行。
        let p3_vui = Some(Cicp {
            primaries: 12,
            transfer: 1,
            matrix: 6,
            full_range: true,
        });
        assert!(resolve_color(false, None, p3_vui, true).is_ok());

        let meadow_nclx = Some(Cicp {
            primaries: 1,
            transfer: 1,
            matrix: 1,
            full_range: true,
        });
        assert_eq!(
            resolve_color(true, meadow_nclx, None, true).unwrap(),
            YuvParams {
                matrix: YuvMatrix::Bt709,
                full_range: true
            }
        );

        // 即使有 ICC,未知/BT.2020 矩阵(matrix 9)依然在 Axis 1 拒绝。
        let bt2020_matrix = Some(Cicp {
            primaries: 1,
            transfer: 13,
            matrix: 9,
            full_range: false,
        });
        let err = resolve_color(true, bt2020_matrix, None, true).unwrap_err();
        assert!(err.contains("matrix 9"), "{err}");
    }

    #[test]
    fn no_icc_refuses_hdr_transfers_and_wide_primaries() {
        // 无 ICC 时 HDR PQ(16)、HLG(18)、线性(8)与宽色域 BT.2020(9)/P3(12)一律拒绝。
        for (primaries, transfer, needle) in [
            (9, 13, "primaries 9"),
            (12, 13, "primaries 12"),
            (1, 16, "transfer 16"),
            (1, 18, "transfer 18"),
            (1, 8, "transfer 8"),
        ] {
            let nclx = Some(Cicp {
                primaries,
                transfer,
                matrix: 1,
                full_range: false,
            });
            let err = resolve_color(true, nclx, None, false).unwrap_err();
            assert!(err.contains(needle), "{err}");
        }
    }

    // ---- 3. YUV→RGB8 / RGB16 手算金样(8/10-bit 4:2:0 × matrix 1/6 × Limited/Full)----

    fn frame_420(w: u32, h: u32, bit_depth: u8, y: Vec<u16>, cb: Vec<u16>, cr: Vec<u16>) -> Frame {
        let cw = w / 2;
        let ch = h / 2;
        Frame {
            widths: [w, cw, cw],
            heights: [h, ch, ch],
            planes: [y, cb, cr],
            bit_depth: [bit_depth, bit_depth],
            chroma_format: 1,
            full_range: false,
            matrix_coeffs: 2,
        }
    }

    #[test]
    fn yuv_8bit_420_hand_computed_goldens_for_both_ranges_and_matrices() {
        // 8-bit 4:2:0 2×2 块:
        // (a) Limited 端点与中点(Y=16, 235, 128, 63; Cb=Cr=128):
        //     Y=16 → 0; Y=235 → 255; Y=128 → (128-16)/219*255 = 130.41 → 130;
        //     Y=63 → (63-16)/219*255 = 54.73 → 55.
        let f_lim = frame_420(2, 2, 8, vec![16, 235, 128, 63], vec![128], vec![128]);
        for matrix in [YuvMatrix::Bt709, YuvMatrix::Bt601] {
            let HeicPixels::Rgba8(out) = convert_frame_to_rgb_buffer(
                &f_lim,
                YuvParams {
                    matrix,
                    full_range: false,
                },
                8,
            ) else {
                panic!("expected Rgba8");
            };
            assert_eq!(&out[0..4], &[0, 0, 0, 255], "Y=16 limited black");
            assert_eq!(&out[4..8], &[255, 255, 255, 255], "Y=235 limited white");
            assert_eq!(&out[8..12], &[130, 130, 130, 255], "Y=128 limited mid");
            assert_eq!(&out[12..16], &[55, 55, 55, 255], "Y=63 limited");
        }

        // (b) Full 端点与中点(Y=0, 255, 128, 64; Cb=Cr=128):精确还原 Y。
        let f_full = frame_420(2, 2, 8, vec![0, 255, 128, 64], vec![128], vec![128]);
        let HeicPixels::Rgba8(out) = convert_frame_to_rgb_buffer(
            &f_full,
            YuvParams {
                matrix: YuvMatrix::Bt601,
                full_range: true,
            },
            8,
        ) else {
            panic!("expected Rgba8");
        };
        assert_eq!(&out[0..4], &[0, 0, 0, 255]);
        assert_eq!(&out[4..8], &[255, 255, 255, 255]);
        assert_eq!(&out[8..12], &[128, 128, 128, 255]);
        assert_eq!(&out[12..16], &[64, 64, 64, 255]);

        // (c) 彩色点区分 BT.709(1) 与 BT.601(6):
        //     Limited 8-bit: Y=128, Cb=64, Cr=200:
        //     ey = 112/219 = 0.511415525, pb = -64/224 = -2/7, pr = 72/224 = 9/28.
        //     BT.709 (Kr=0.2126, Kb=0.0722):
        //       R = ey + 1.5748*pr = 1.017594 → clip 255
        //       B = ey + 1.8556*pb = -0.018756 → clip 0
        //       G = (ey - 0.2126*R - 0.0722*B)/0.7152 = 0.414470 → *255 = 105.69 → 106
        //     BT.601 (Kr=0.299, Kb=0.114):
        //       R = ey + 1.402*pr = 0.962058 → *255 = 245.32 → 245
        //       B = ey + 1.772*pb = 0.005130 → *255 = 1.31 → 1
        //       G = (ey - 0.299*R - 0.114*B)/0.587 = 0.380200 → *255 = 96.95 → 97
        let f_col = frame_420(2, 2, 8, vec![128; 4], vec![64], vec![200]);
        let HeicPixels::Rgba8(o709) = convert_frame_to_rgb_buffer(
            &f_col,
            YuvParams {
                matrix: YuvMatrix::Bt709,
                full_range: false,
            },
            8,
        ) else {
            panic!("expected Rgba8");
        };
        assert_eq!(&o709[0..4], &[255, 106, 0, 255]);
        let HeicPixels::Rgba8(o601) = convert_frame_to_rgb_buffer(
            &f_col,
            YuvParams {
                matrix: YuvMatrix::Bt601,
                full_range: false,
            },
            8,
        ) else {
            panic!("expected Rgba8");
        };
        assert_eq!(&o601[0..4], &[245, 97, 1, 255]);
    }

    #[test]
    fn yuv_10bit_420_hand_computed_goldens_bypass_8bit_truncation() {
        // 10-bit 4:2:0 Limited: offset=64, y_scale=876, mid=512, c_scale=896.
        // Y=64 → 0; Y=940 → 65535; Y=512 → (512-64)/876*65535 = 33515.62 → 33516;
        // Y=513(相邻 10-bit 码值,若经 8-bit 会塌缩成同值)→ (513-64)/876*65535 = 33590.43 → 33590。
        let f_lim = frame_420(2, 2, 10, vec![64, 940, 512, 513], vec![512], vec![512]);
        let HeicPixels::Rgb16(out) = convert_frame_to_rgb_buffer(
            &f_lim,
            YuvParams {
                matrix: YuvMatrix::Bt709,
                full_range: false,
            },
            10,
        ) else {
            panic!("expected Rgb16");
        };
        assert_eq!(&out[0..3], &[0, 0, 0]);
        assert_eq!(&out[3..6], &[65535, 65535, 65535]);
        assert_eq!(&out[6..9], &[33516, 33516, 33516]);
        assert_eq!(&out[9..12], &[33590, 33590, 33590]);
        // 相邻 10-bit 码值差 74/65535,远小于 1 LSB@8-bit(257),证明未经 8-bit 中转。
        assert_ne!(out[6], out[9]);

        // 10-bit 4:2:0 Full: Y=0 → 0, Y=1023 → 65535, Y=512 → 512/1023*65535 = 32799.53 → 32800,
        // Y=513 → 513/1023*65535 = 32863.59 → 32864。
        let f_full = frame_420(2, 2, 10, vec![0, 1023, 512, 513], vec![512], vec![512]);
        let HeicPixels::Rgb16(out) = convert_frame_to_rgb_buffer(
            &f_full,
            YuvParams {
                matrix: YuvMatrix::Bt601,
                full_range: true,
            },
            10,
        ) else {
            panic!("expected Rgb16");
        };
        assert_eq!(&out[0..3], &[0, 0, 0]);
        assert_eq!(&out[3..6], &[65535, 65535, 65535]);
        assert_eq!(&out[6..9], &[32800, 32800, 32800]);
        assert_eq!(&out[9..12], &[32864, 32864, 32864]);

        // 10-bit Full BT.709 vs BT.601 彩色点:Y=512, Cb=256, Cr=768:
        // ey = 512/1023, pb = -256/1023, pr = 256/1023.
        // BT.709: R = (512 + 1.5748*256)/1023 = 0.894574 → 58626
        //         B = (512 - 1.8556*256)/1023 = 0.036135 → 2368
        //         G = (ey - 0.2126*R - 0.0722*B)/0.7152 = 0.430220 → 28194
        // BT.601: R = (512 + 1.402*256)/1023 = 0.851331 → 55792
        //         B = (512 - 1.772*256)/1023 = 0.057056 → 3739
        //         G = (ey - 0.299*R - 0.114*B)/0.587 = 0.407901 → 26732
        let f_col = frame_420(2, 2, 10, vec![512; 4], vec![256], vec![768]);
        let HeicPixels::Rgb16(c709) = convert_frame_to_rgb_buffer(
            &f_col,
            YuvParams {
                matrix: YuvMatrix::Bt709,
                full_range: true,
            },
            10,
        ) else {
            panic!("expected Rgb16");
        };
        assert_eq!(&c709[0..3], &[58626, 28194, 2368]);
        let HeicPixels::Rgb16(c601) = convert_frame_to_rgb_buffer(
            &f_col,
            YuvParams {
                matrix: YuvMatrix::Bt601,
                full_range: true,
            },
            10,
        ) else {
            panic!("expected Rgb16");
        };
        assert_eq!(&c601[0..3], &[55792, 26732, 3739]);
    }

    // ---- 4. ipma 关联序变换:irot / imir / clap 非对称图案钉测 ----

    #[test]
    fn ipma_order_irot_imir_clap_matches_iso_23008_12() {
        // 3×2 非对称 RGBA 图案(每个像素 R 通道唯一 1..=6):
        //   [1, 2, 3]
        //   [4, 5, 6]
        let make = || {
            HeicPixels::Rgba8(vec![
                1, 0, 0, 255, 2, 0, 0, 255, 3, 0, 0, 255, // row 0
                4, 0, 0, 255, 5, 0, 0, 255, 6, 0, 0, 255, // row 1
            ])
        };
        let reds = |p: &HeicPixels| -> Vec<u8> {
            let HeicPixels::Rgba8(b) = p else { panic!() };
            b.as_chunks::<4>().0.iter().map(|px| px[0]).collect()
        };

        // irot 1 = 90° CCW → 2×3:
        //   [3, 6]
        //   [2, 5]
        //   [1, 4]
        let mut p = make();
        let (w, h) = rotate_rgb_in_place(&mut p, 3, 2, 1);
        assert_eq!((w, h), (2, 3));
        assert_eq!(reds(&p), vec![3, 6, 2, 5, 1, 4]);

        // irot 3 = 270° CCW (90° CW, iPhone/HMD 竖拍) → 2×3:
        //   [4, 1]
        //   [5, 2]
        //   [6, 3]
        let mut p = make();
        let (w, h) = rotate_rgb_in_place(&mut p, 3, 2, 3);
        assert_eq!((w, h), (2, 3));
        assert_eq!(reds(&p), vec![4, 1, 5, 2, 6, 3]);

        // imir axis 0 = 上下翻转 → [4, 5, 6 / 1, 2, 3]
        let mut p = make();
        mirror_rgb_in_place(&mut p, 3, 2, 0);
        assert_eq!(reds(&p), vec![4, 5, 6, 1, 2, 3]);

        // imir axis 1 = 左右翻转 → [3, 2, 1 / 6, 5, 4]
        let mut p = make();
        mirror_rgb_in_place(&mut p, 3, 2, 1);
        assert_eq!(reds(&p), vec![3, 2, 1, 6, 5, 4]);

        // 关联序敏感性验证:先 clap(取右 2×2 = [2,3/5,6])再 irot 3 (= [5,2/6,3])
        // 与先 irot 3 再 clap 不同;按 ipma 顺序执行必须得到 [5,2,6,3]。
        let mut p = make();
        let clap = Clap::for_rect(
            3,
            2,
            oxideav_heif::CropRect {
                x: 1,
                y: 0,
                width: 2,
                height: 2,
            },
        );
        let props = ItemProperties::new(vec![
            PropertyEntry::new(1, true, Property::Clap(clap)),
            PropertyEntry::new(2, true, Property::Irot(Irot::new(3))),
            PropertyEntry::new(3, true, Property::Imir(Imir::new(1))),
        ]);
        let (w, h) = apply_rgb_transforms(&mut p, 3, 2, &props).unwrap();
        assert_eq!((w, h), (2, 2));
        // clap → [2,3 / 5,6]; irot 3 → [5,2 / 6,3]; imir 1(左右) → [2,5 / 3,6]
        assert_eq!(reds(&p), vec![2, 5, 3, 6]);
    }

    #[test]
    fn clap_rejects_zero_denominator_and_out_of_bounds() {
        let zero_den = Clap::new(2, 0, 2, 1, 0, 1, 0, 1);
        let props =
            ItemProperties::new(vec![PropertyEntry::new(1, true, Property::Clap(zero_den))]);
        let mut p = HeicPixels::Rgba8(vec![0; 4 * 4 * 4]);
        assert!(apply_rgb_transforms(&mut p, 4, 4, &props).is_err());

        let oob = Clap::integer(6, 4, 0, 0);
        let props = ItemProperties::new(vec![PropertyEntry::new(1, true, Property::Clap(oob))]);
        assert!(apply_rgb_transforms(&mut p, 4, 4, &props).is_err());
    }

    // ---- 5. 隐藏接口编译期哨兵钉测(oxideav-heif::ImageNode + heifer::params::Sps)----

    #[test]
    fn pinned_hidden_api_sentinel_for_oxideav_heif_and_heifer() {
        // 精确锁版 =0.0.13 / =1.7.0 的 #[doc(hidden)] 面若未来升级改动,
        // 本测试在编译期即告警,防止静默漂移。
        let _check_node = |n: &ImageNode| {
            let _ = (
                &n.item,
                &n.kind,
                &n.properties,
                &n.inputs,
                &n.other_auxiliaries,
            );
        };
        let _check_sps = |rbsp: &[u8]| -> Option<u8> {
            let sps = heifer_hevc_dec::params::Sps::parse(rbsp).ok()?;
            sps.vui.map(|v| {
                let _ = (
                    v.video_full_range_flag,
                    v.colour_primaries,
                    v.transfer_characteristics,
                );
                v.matrix_coeffs
            })
        };
        assert_eq!(_check_sps(&[]), None);
        let _ = _check_node;
    }

    // ---- 6. 坏输入与纯序列 / identity-420 拒绝 ----

    #[test]
    fn bad_inputs_and_pure_sequence_fail_cleanly_without_panicking() {
        let term = AtomicBool::new(false);
        assert!(decode_still(b"", 512 * 1024 * 1024, &term).is_err());
        assert!(decode_still(&ftyp(b"heic", &[b"mif1"]), 512 * 1024 * 1024, &term).is_err());

        // 仅含 msf1 品牌且无 meta 的纯序列容器 -> 用户级拒绝并点名 sequence。
        let mut pure_seq = ftyp(b"msf1", &[b"msf1", b"hevc", b"iso8"]);
        // 追加空 moov box
        pure_seq.extend_from_slice(&8u32.to_be_bytes());
        pure_seq.extend_from_slice(b"moov");
        let err = decode_still(&pure_seq, 512 * 1024 * 1024, &term).unwrap_err();
        assert!(err.contains("sequence"), "{err}");

        // identity 矩阵配 4:2:0 拒绝。
        let f = frame_420(2, 2, 8, vec![0; 4], vec![128], vec![128]);
        let err = validate_decoded_frame(&f, YuvMatrix::Identity).unwrap_err();
        assert!(err.contains("4:4:4"), "{err}");

        // 超出 max_pixels 预算的头信息拒绝。
        let err = check_buffer_budget(16384, 8192, 8, 512 * 1024 * 1024).unwrap_err();
        assert!(err.contains("exceeds"), "{err}");

        // 显式 decode_options 必须钉死 max_pixels = 1 << 26。
        assert_eq!(decode_options().max_pixels, 1 << 26);

        // 合成的超大 grid(头信息总工作量超 1<<26)在解码任何 tile 前拒绝。
        let hvcc = oxideav_heif::HevcConfig::parse(&[
            0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x5d, 0xf0,
            0x00, 0xfc, 0xfd, 0xf8, 0xf8, 0x00, 0x00, 0x0f, 0x00,
        ])
        .unwrap();
        let mut w = oxideav_heif::HeifWriter::new();
        let mut ids = Vec::new();
        for _ in 0..4 {
            ids.push(w.add_coded_item(
                *b"hvc1",
                vec![0, 0, 0, 1, 0x26, 0x01],
                vec![
                    (Property::Ispe(oxideav_heif::Ispe::new(4096, 4096)), false),
                    (Property::HvcC(hvcc.clone()), true),
                ],
            ));
        }
        // 4 × (4096×4096) = 67,108,864 (刚好 = 1<<26),再加一排 2×4=8 块 = 2×(1<<26) 必拒。
        let mut w2 = oxideav_heif::HeifWriter::new();
        let mut ids2 = Vec::new();
        for _ in 0..8 {
            ids2.push(w2.add_coded_item(
                *b"hvc1",
                vec![0, 0, 0, 1, 0x26, 0x01],
                vec![
                    (Property::Ispe(oxideav_heif::Ispe::new(4096, 4096)), false),
                    (Property::HvcC(hvcc.clone()), true),
                ],
            ));
        }
        let gid = w2
            .add_grid(GridDescriptor::new(2, 4, 8192, 8192), &ids2, vec![])
            .unwrap();
        w2.set_primary(gid);
        let bytes = w2.write_to_vec().unwrap();
        let err = decode_still(&bytes, 512 * 1024 * 1024, &term).unwrap_err();
        assert!(err.contains("total tile work"), "{err}");

        // 覆盖不足的 grid(2×2 的 256×256 tile 声明 1000×1000 输出)在解码前拒绝。
        let mut w3 = oxideav_heif::HeifWriter::new();
        let mut ids3 = Vec::new();
        for _ in 0..4 {
            ids3.push(w3.add_coded_item(
                *b"hvc1",
                vec![0, 0, 0, 1, 0x26, 0x01],
                vec![
                    (Property::Ispe(oxideav_heif::Ispe::new(256, 256)), false),
                    (Property::HvcC(hvcc.clone()), true),
                ],
            ));
        }
        let gid3 = w3
            .add_grid(GridDescriptor::new(2, 2, 1000, 1000), &ids3, vec![])
            .unwrap();
        w3.set_primary(gid3);
        let bytes3 = w3.write_to_vec().unwrap();
        let err3 = decode_still(&bytes3, 512 * 1024 * 1024, &term).unwrap_err();
        assert!(err3.contains("do not cover"), "{err3}");

        // 含未知 essential 属性的 hvc1 拒绝。
        let mut w4 = oxideav_heif::HeifWriter::new();
        let id4 = w4.add_coded_item(
            *b"hvc1",
            vec![0, 0, 0, 1, 0x26, 0x01],
            vec![
                (Property::Ispe(oxideav_heif::Ispe::new(16, 16)), false),
                (Property::HvcC(hvcc.clone()), true),
                (
                    Property::Unknown(oxideav_heif::RawProperty::new(
                        *b"xxxx",
                        None,
                        vec![1, 2, 3, 4],
                        0,
                    )),
                    true,
                ),
            ],
        );
        w4.set_primary(id4);
        let bytes4 = w4.write_to_vec().unwrap();
        let err4 = decode_still(&bytes4, 512 * 1024 * 1024, &term).unwrap_err();
        assert!(err4.contains("xxxx"), "{err4}");
        let _ = ids;
    }

    #[test]
    fn yuv_444_422_mono_and_12bit_kernels_produce_exact_expected_values() {
        // 合成平面覆盖 4:4:4 identity、4:2:2、单色、12-bit(无真机样张时的纯核钉测)。
        // (a) 4:4:4 identity 8-bit: Y=G=200, Cb=B=100, Cr=R=50 → [50, 200, 100, 255]
        let f444 = Frame {
            widths: [1, 1, 1],
            heights: [1, 1, 1],
            planes: [vec![200], vec![100], vec![50]],
            bit_depth: [8, 8],
            chroma_format: 3,
            full_range: true,
            matrix_coeffs: 0,
        };
        assert_eq!(
            convert_frame_to_rgb_buffer(
                &f444,
                YuvParams {
                    matrix: YuvMatrix::Identity,
                    full_range: true
                },
                8
            ),
            HeicPixels::Rgba8(vec![50, 200, 100, 255])
        );

        // (b) monochrome 12-bit Full: 0 → 0, 4095 → 65535
        let fmono = Frame {
            widths: [2, 0, 0],
            heights: [1, 0, 0],
            planes: [vec![0, 4095], vec![], vec![]],
            bit_depth: [12, 12],
            chroma_format: 0,
            full_range: true,
            matrix_coeffs: 6,
        };
        assert_eq!(
            convert_frame_to_rgb_buffer(
                &fmono,
                YuvParams {
                    matrix: YuvMatrix::Bt601,
                    full_range: true
                },
                12
            ),
            HeicPixels::Rgb16(vec![0, 0, 0, 65535, 65535, 65535])
        );

        // (c) 4:2:2 10-bit Limited: 2×1 块共享单色度样本(mid=512), Y=64→0, Y=940→65535
        let f422 = Frame {
            widths: [2, 1, 1],
            heights: [1, 1, 1],
            planes: [vec![64, 940], vec![512], vec![512]],
            bit_depth: [10, 10],
            chroma_format: 2,
            full_range: false,
            matrix_coeffs: 1,
        };
        assert_eq!(
            convert_frame_to_rgb_buffer(
                &f422,
                YuvParams {
                    matrix: YuvMatrix::Bt709,
                    full_range: false
                },
                10
            ),
            HeicPixels::Rgb16(vec![0, 0, 0, 65535, 65535, 65535])
        );
    }

    // ---- 7. ISO 21496-1 增益图 HDR 数学金样、几何对齐、宽色域与结构发现 ----

    fn rat(num: i64, den: u32) -> oxideav_heif::gainmap::Rational {
        oxideav_heif::gainmap::Rational { num, den }
    }

    fn simple_mono_meta(
        base_hr: (i64, u32),
        alt_hr: (i64, u32),
        g_min: (i64, u32),
        g_max: (i64, u32),
        gamma: (i64, u32),
        offset: (i64, u32),
        use_base_cs: bool,
    ) -> GainMapMetadata {
        let ch = oxideav_heif::gainmap::GainMapChannel::new(
            rat(g_min.0, g_min.1),
            rat(g_max.0, g_max.1),
            rat(gamma.0, gamma.1),
            rat(offset.0, offset.1),
            rat(offset.0, offset.1),
        );
        GainMapMetadata::new(
            0,
            0,
            false,
            use_base_cs,
            rat(base_hr.0, base_hr.1),
            rat(alt_hr.0, alt_hr.1),
            vec![ch],
        )
    }

    #[test]
    fn iso21496_hand_computed_gain_highlights_zero_global_brightening_and_weight_adaptation() {
        // 3×1 sRGB 底图:
        // px0 = (255,255,255) (L=1.0), G = 0.0 -> 必须严格保持 1.0 (零全局提亮!)
        // px1 = (255,255,255) (L=1.0), G = 2.0 -> W=1.0 时 (1 + 1/64)*4 - 1/64 = 4.046875
        // px2 = (188,188,188) (L≈0.502886), G = 1.0 -> W=0.5 时 (L + 1/64)*sqrt(2) - 1/64
        let rgba = vec![255u8, 255, 255, 255, 255, 255, 255, 255, 188, 188, 188, 255];
        let meta = simple_mono_meta((0, 1), (2, 1), (0, 1), (2, 1), (1, 1), (1, 64), true);
        let gain = HeicGainMap {
            width: 3,
            height: 1,
            plane: GainPlane::Mono(vec![0.0, 2.0, 1.0]),
            metadata: meta,
            alt_primaries: None,
            tmap_transforms: Vec::new(),
        };

        // H_target = 0.0 (SDR / WCG-only): weight == 0 -> 拒绝进入 HDR 合成。
        assert!(
            apply_iso21496_gain_map_to_scrgb_f16(
                3,
                1,
                BaseLinearInput::Rgba8(&rgba),
                1,
                13,
                &gain,
                0.0
            )
            .is_err()
        );

        // H_target = 2.5 (>= H_alt=2.0) -> W = 1.0 (不再放大超 alt_headroom)。
        let (w, h, full_halves) = apply_iso21496_gain_map_to_scrgb_f16(
            3,
            1,
            BaseLinearInput::Rgba8(&rgba),
            1,
            13,
            &gain,
            2.5,
        )
        .unwrap();
        assert_eq!((w, h), (3, 1));
        let px0_r = crate::pixels::f16_bits_to_f32(full_halves[0]);
        let px1_r = crate::pixels::f16_bits_to_f32(full_halves[4]);
        let px2_r = crate::pixels::f16_bits_to_f32(full_halves[8]);
        assert!((px0_r - 1.0).abs() < 1e-3, "G=0 must not brighten: {px0_r}");
        assert!(
            (px1_r - 4.046875).abs() < 0.01,
            "px1 full HDR expected 4.046875, got {px1_r}"
        );
        let l188 = transfer_to_linear(188.0 / 255.0, 13).unwrap();
        let exp_px2_full = ((l188 + 1.0 / 64.0) * 2.0 - 1.0 / 64.0) as f32;
        assert!(
            (px2_r - exp_px2_full).abs() < 0.005,
            "px2 full expected {exp_px2_full}, got {px2_r}"
        );
        assert_eq!(full_halves[3], crate::pixels::F16_OPAQUE);

        // H_target = 1.0 (半程 HDR headroom) -> W = 0.5。
        let (_, _, half_halves) = apply_iso21496_gain_map_to_scrgb_f16(
            3,
            1,
            BaseLinearInput::Rgba8(&rgba),
            1,
            13,
            &gain,
            1.0,
        )
        .unwrap();
        let px0_half = crate::pixels::f16_bits_to_f32(half_halves[0]);
        let px1_half = crate::pixels::f16_bits_to_f32(half_halves[4]);
        let px2_half = crate::pixels::f16_bits_to_f32(half_halves[8]);
        assert!((px0_half - 1.0).abs() < 1e-3);
        let exp_px1_half = ((1.0 + 1.0 / 64.0) * 2.0 - 1.0 / 64.0) as f32; // 2^(0.5*2) = 2
        let exp_px2_half = ((l188 + 1.0 / 64.0) * 2.0f64.sqrt() - 1.0 / 64.0) as f32;
        assert!(
            (px1_half - exp_px1_half).abs() < 0.005,
            "px1_half={px1_half}"
        );
        assert!(
            (px2_half - exp_px2_half).abs() < 0.005,
            "px2_half={px2_half}"
        );
    }

    #[test]
    fn iso21496_bilinear_resampling_aligns_half_res_gain_to_base_centers() {
        // 2×1 增益图 [0.0, 2.0] 采样到 4×1 纯白底图(offset=0, W=1.0):
        // x=0: sx = 0.5*0.5 - 0.5 = -0.25 -> clamp 0.0 -> G = 0.0 -> 2^0 = 1.0
        // x=1: sx = 1.5*0.5 - 0.5 =  0.25 -> G = 0.5 -> 2^0.5 = 1.4142
        // x=2: sx = 2.5*0.5 - 0.5 =  0.75 -> G = 1.5 -> 2^1.5 = 2.8284
        // x=3: sx = 3.5*0.5 - 0.5 =  1.25 -> clamp 1.0 -> G = 2.0 -> 2^2 = 4.0
        let rgba = [255u8, 255, 255, 255].repeat(4);
        let meta = simple_mono_meta((0, 1), (2, 1), (0, 1), (2, 1), (1, 1), (0, 1), true);
        let gain = HeicGainMap {
            width: 2,
            height: 1,
            plane: GainPlane::Mono(vec![0.0, 2.0]),
            metadata: meta,
            alt_primaries: None,
            tmap_transforms: Vec::new(),
        };
        let (_, _, halves) = apply_iso21496_gain_map_to_scrgb_f16(
            4,
            1,
            BaseLinearInput::Rgba8(&rgba),
            1,
            13,
            &gain,
            2.0,
        )
        .unwrap();
        let got: Vec<f32> = (0..4)
            .map(|x| crate::pixels::f16_bits_to_f32(halves[x * 4]))
            .collect();
        let expected = [1.0f32, 2.0f32.powf(0.5), 2.0f32.powf(1.5), 4.0];
        for (i, (g, e)) in got.iter().zip(expected.iter()).enumerate() {
            assert!((g - e).abs() < 0.01, "x={i}: got={g}, exp={e}");
        }
    }

    #[test]
    fn iso21496_display_p3_preserves_wide_gamut_and_matches_p3_to_709_matrix() {
        // 核对 primaries_matrix(12, 1) 与 pixels::p3_to_709_matrix 完全一致。
        let m = primaries_matrix(12, 1).unwrap().unwrap();
        let ref_m = crate::pixels::p3_to_709_matrix();
        for r in 0..3 {
            for c in 0..3 {
                assert!((m[r][c] - ref_m[r][c]).abs() < 1e-12);
            }
        }
        // Display P3 纯红 (B=0, G=0, R=65535), offset=0, G=1.0, W=1.0 ->
        // 线性 P3 (2.0, 0, 0) 转 scRGB 后 R > 2.4 且 G < 0 (超 BT.709 宽色域未钳位!)。
        let bgr16 = [0u16, 0, 65535];
        let meta = simple_mono_meta((0, 1), (1, 1), (0, 1), (1, 1), (1, 1), (0, 1), true);
        let gain = HeicGainMap {
            width: 1,
            height: 1,
            plane: GainPlane::Mono(vec![1.0]),
            metadata: meta,
            alt_primaries: Some(9),
            tmap_transforms: vec![TmapTransform::Irot(1)],
        };
        let (ow, oh, halves) = apply_iso21496_gain_map_to_scrgb_f16(
            1,
            1,
            BaseLinearInput::Bgr16(&bgr16),
            12,
            13,
            &gain,
            1.0,
        )
        .unwrap();
        assert_eq!((ow, oh), (1, 1));
        let r = crate::pixels::f16_bits_to_f32(halves[0]);
        let g = crate::pixels::f16_bits_to_f32(halves[1]);
        assert!(
            r > 2.4,
            "Display P3 red boosted in scRGB must exceed 2.4, got {r}"
        );
        assert!(
            g < -0.05,
            "Display P3 wide gamut negative G must survive unclipped, got {g}"
        );
    }

    #[test]
    fn find_paired_tmap_matches_altr_dimg_and_rejects_auxl_or_mismatched_base() {
        let mut w = oxideav_heif::HeifWriter::new();
        let hvcc = HevcConfig::parse(&[
            0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x5d, 0xf0,
            0x00, 0xfc, 0xfd, 0xf8, 0xf8, 0x00, 0x00, 0x0f, 0x00,
        ])
        .unwrap();
        let props = vec![
            (
                Property::Ispe(oxideav_heif::props::Ispe::new(16, 16)),
                false,
            ),
            (Property::HvcC(hvcc), true),
        ];
        let base_id = w.add_coded_item(*b"hvc1", vec![0, 0, 0, 1, 0x26, 0x01], props.clone());
        let gain_id = w.add_coded_item(*b"hvc1", vec![0, 0, 0, 1, 0x26, 0x01], props.clone());
        let aux_id = w.add_coded_item(*b"hvc1", vec![0, 0, 0, 1, 0x26, 0x01], props);
        let meta_gm = simple_mono_meta((0, 1), (2, 1), (0, 1), (2, 1), (1, 1), (1, 64), true);
        let tmap_id = w
            .add_tone_map(
                base_id,
                gain_id,
                &meta_gm,
                Property::Colr(Colr::MIAF_DEFAULT),
                vec![],
            )
            .unwrap();
        w.set_primary(base_id);
        w.add_reference(oxideav_heif::meta::reference::AUXL, aux_id, vec![base_id]);
        // `add_tone_map` 按 MIAF Amd 1 自动写入 `altr [tmap_id, base_id]` 与
        // `dimg [base_id, gain_id]`: 主图精确匹配 `(tmap_id, gain_id)`,
        // 而 `auxl` 项或非底图项均不误匹配。
        let bytes = w.write_to_vec().unwrap();
        let file = HeifFile::parse_borrowed(&bytes).unwrap();
        let meta = file.meta.as_ref().unwrap();
        assert_eq!(find_paired_tmap(meta, base_id), Some((tmap_id, gain_id)));
        assert_eq!(find_paired_tmap(meta, aux_id), None);
        assert_eq!(find_paired_tmap(meta, gain_id), None);
    }

    #[test]
    fn iso21496_alt_colour_space_rejects_missing_unspecified_and_unknown_primaries() {
        // 1. primaries_matrix 两参数相同时同样必须校验原色受支持,不得放行未知原色。
        assert!(primaries_matrix(1, 1).unwrap().is_none());
        assert!(primaries_matrix(2, 1).unwrap().is_none());
        assert!(primaries_matrix(12, 12).unwrap().is_none());
        assert!(primaries_matrix(9, 9).unwrap().is_none());
        assert!(primaries_matrix(99, 99).is_err());
        assert!(primaries_matrix(0, 0).is_err());

        let rgba = [255u8, 128, 64, 255];
        let make_gain = |use_base_cs: bool, alt_primaries: Option<u16>| HeicGainMap {
            width: 1,
            height: 1,
            plane: GainPlane::Mono(vec![1.0]),
            metadata: simple_mono_meta((0, 1), (1, 1), (0, 1), (1, 1), (1, 1), (0, 1), use_base_cs),
            alt_primaries,
            tmap_transforms: Vec::new(),
        };

        // 2. !use_base_colour_space: 缺失 nclx / unspecified(2) / 未知原色全部拒绝,
        //    绝不回填底图 primaries 或静默按 BT.709 猜色(即使与 base_primaries 相同)。
        for (base_p, alt_p, label) in [
            (1u16, None, "missing_alt_on_bt709_base"),
            (12, None, "missing_alt_on_p3_base"),
            (1, Some(2), "unspecified_alt_on_bt709_base"),
            (2, Some(2), "unspecified_alt_on_unspecified_base"),
            (12, Some(2), "unspecified_alt_on_p3_base"),
            (1, Some(10), "unsupported_alt_10"),
            (99, Some(99), "unsupported_equal_99"),
        ] {
            let gain = make_gain(false, alt_p);
            let err = apply_iso21496_gain_map_to_scrgb_f16(
                1,
                1,
                BaseLinearInput::Rgba8(&rgba),
                base_p,
                13,
                &gain,
                1.0,
            )
            .unwrap_err();
            assert!(
                err.contains("primaries"),
                "{label}: expected primaries error, got {err}"
            );
        }

        // 3. !use_base_colour_space + 明确受支持目标原色(BT.709 / BT.2020 / Display P3)正常合成。
        for alt_p in [1u16, 9, 12] {
            let gain = make_gain(false, Some(alt_p));
            let (w, h, halves) = apply_iso21496_gain_map_to_scrgb_f16(
                1,
                1,
                BaseLinearInput::Rgba8(&rgba),
                1,
                13,
                &gain,
                1.0,
            )
            .unwrap_or_else(|e| panic!("alt_p={alt_p} should succeed: {e}"));
            assert_eq!((w, h), (1, 1));
            let r = crate::pixels::f16_bits_to_f32(halves[0]);
            // offset=0, G=1.0, W=1.0 -> 线性亮度翻倍,R 必须明显 > 1.0。
            assert!(r > 1.9, "alt_p={alt_p}: expected boosted R > 1.9, got {r}");
        }

        // 4. use_base_colour_space == true 正常路径不受 alt_primaries 缺失/2/未知影响。
        for alt_p in [None, Some(2), Some(99)] {
            let gain = make_gain(true, alt_p);
            let (w, h, halves) = apply_iso21496_gain_map_to_scrgb_f16(
                1,
                1,
                BaseLinearInput::Rgba8(&rgba),
                1,
                13,
                &gain,
                1.0,
            )
            .unwrap_or_else(|e| panic!("use_base=true with alt={alt_p:?} failed: {e}"));
            assert_eq!((w, h), (1, 1));
            let r = crate::pixels::f16_bits_to_f32(halves[0]);
            assert!((r - 2.0).abs() < 0.01, "alt={alt_p:?}: got {r}");
        }
    }

    #[test]
    fn try_decode_paired_gain_map_rejects_ambiguous_alt_primaries_before_decoding_gain() {
        let hvcc = HevcConfig::parse(&[
            0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x5d, 0xf0,
            0x00, 0xfc, 0xfd, 0xf8, 0xf8, 0x00, 0x00, 0x0f, 0x00,
        ])
        .unwrap();
        let base_props = vec![
            (
                Property::Ispe(oxideav_heif::props::Ispe::new(16, 16)),
                false,
            ),
            (Property::HvcC(hvcc), true),
        ];
        // gain_id 携带无效占位码流: 只有通过早期 tmap 校验才会进入 decode_gain_map_node
        // 并触发 "gain map HEVC decode failed",以此证明不明确的目标原色在解增益图之前即已拦截降级。
        let run_case = |use_base_cs: bool, colr: Colr| -> String {
            let mut w = oxideav_heif::HeifWriter::new();
            let base_id =
                w.add_coded_item(*b"hvc1", vec![0, 0, 0, 1, 0x26, 0x01], base_props.clone());
            let gain_id =
                w.add_coded_item(*b"hvc1", vec![0, 0, 0, 2, 0x26, 0x01], base_props.clone());
            let meta_gm =
                simple_mono_meta((0, 1), (2, 1), (0, 1), (2, 1), (1, 1), (1, 64), use_base_cs);
            let tmap_id = w
                .add_tone_map(base_id, gain_id, &meta_gm, Property::Colr(colr), vec![])
                .unwrap();
            w.set_primary(base_id);
            let bytes = w.write_to_vec().unwrap();
            let file = HeifFile::parse_borrowed(&bytes).unwrap();
            let meta = file.meta.as_ref().unwrap();
            let term = AtomicBool::new(false);
            match try_decode_paired_gain_map(
                &file,
                meta,
                tmap_id,
                gain_id,
                true,
                256,
                512 * 1024 * 1024,
                2.0,
                &term,
            ) {
                GainMapAttempt::Degraded(reason) => reason,
                other => panic!(
                    "expected Degraded, got {:?}",
                    match other {
                        GainMapAttempt::Terminated => "Terminated",
                        GainMapAttempt::NotNeeded { .. } => "NotNeeded",
                        GainMapAttempt::Decoded(_) => "Decoded",
                        GainMapAttempt::Degraded(_) => unreachable!(),
                    }
                ),
            }
        };

        // 仅 ICC 无 nclx -> 在解增益图前提前拒绝,不猜色。
        let icc_only = run_case(
            false,
            Colr::Icc {
                restricted: false,
                profile: vec![0x01, 0x02, 0x03, 0x04],
            },
        );
        assert!(
            icc_only.contains("only ICC") && !icc_only.contains("HEVC decode failed"),
            "icc_only: {icc_only}"
        );

        // 既无 nclx 也无 ICC(其他 colr 类型) -> 提前拒绝。
        let no_nclx = run_case(
            false,
            Colr::Other {
                colour_type: *b"xxxx",
                payload: vec![],
            },
        );
        assert!(
            no_nclx.contains("missing explicit colr(nclx)")
                && !no_nclx.contains("HEVC decode failed"),
            "no_nclx: {no_nclx}"
        );

        // nclx.primaries == 2 (unspecified) -> 提前拒绝,不得按 BT.709 放行。
        let unspec = run_case(
            false,
            Colr::Nclx {
                primaries: 2,
                transfer: 13,
                matrix: 6,
                full_range: true,
            },
        );
        assert!(
            unspec.contains("unspecified colour_primaries (2)")
                && !unspec.contains("HEVC decode failed"),
            "unspec: {unspec}"
        );

        // 未知/不支持原色(10) -> 提前拒绝。
        let unknown = run_case(
            false,
            Colr::Nclx {
                primaries: 10,
                transfer: 13,
                matrix: 6,
                full_range: true,
            },
        );
        assert!(
            unknown.contains("unsupported colour_primaries 10")
                && !unknown.contains("HEVC decode failed"),
            "unknown: {unknown}"
        );

        // 明确受支持的 Display P3 (12) -> 通过早期闸门,进入增益图解码(命中 HEVC 解码)。
        let supported = run_case(
            false,
            Colr::Nclx {
                primaries: 12,
                transfer: 13,
                matrix: 6,
                full_range: true,
            },
        );
        assert!(
            supported.contains("gain map HEVC decode failed"),
            "supported alt primaries should reach gain decode: {supported}"
        );

        // use_base_colour_space == true 即使 tmap 仅带 ICC 或 primaries=2 也正常进入增益图解码。
        let use_base_icc = run_case(
            true,
            Colr::Icc {
                restricted: false,
                profile: vec![0x01, 0x02, 0x03, 0x04],
            },
        );
        assert!(
            use_base_icc.contains("gain map HEVC decode failed"),
            "use_base=true with ICC tmap should reach gain decode: {use_base_icc}"
        );
        let use_base_unspec = run_case(
            true,
            Colr::Nclx {
                primaries: 2,
                transfer: 13,
                matrix: 6,
                full_range: true,
            },
        );
        assert!(
            use_base_unspec.contains("gain map HEVC decode failed"),
            "use_base=true with unspecified tmap should reach gain decode: {use_base_unspec}"
        );
    }

    #[test]
    fn gain_plane_mono_extracts_luma_only_even_when_coded_420() {
        // 模拟手机实拍 4:2:0 单通道增益图(容器 nclx 2/2/5/full, Y 范围 67..188,
        // Cb/Cr 故意置非中性值验证单通道路径完全忽略色度、不套 HLG/RGB 矩阵)。
        let frame = Frame {
            widths: [2, 1, 1],
            heights: [2, 1, 1],
            planes: [vec![0, 67, 188, 255], vec![10], vec![240]],
            bit_depth: [8, 8],
            chroma_format: 1, // 4:2:0
            full_range: true,
            matrix_coeffs: 5,
        };
        let meta = simple_mono_meta((0, 1), (2, 1), (0, 1), (2, 1), (1, 1), (1, 64), true);
        let yuv = resolve_gain_yuv(
            true,
            Some(Cicp {
                primaries: 2,
                transfer: 2,
                matrix: 5,
                full_range: true,
            }),
            None,
            false,
        )
        .unwrap();
        let mut plane = GainPlane::Mono(vec![0.0; 4]);
        convert_frame_into_gain_plane(&frame, yuv, 8, &meta, &mut plane, (2, 2), (0, 0));
        let GainPlane::Mono(v) = plane else {
            panic!("expected mono");
        };
        assert!((v[0] - 0.0).abs() < 1e-5);
        assert!((v[1] - (2.0 * 67.0 / 255.0)).abs() < 1e-4);
        assert!((v[2] - (2.0 * 188.0 / 255.0)).abs() < 1e-4);
        assert!((v[3] - 2.0).abs() < 1e-5);
    }

    /// 独立复核 ISO 21496-1 重建全链路(环境变量门控,源码不含任何路径或私人信息):
    /// `RIVIV_HEIC_HDR_SAMPLE=<path> cargo test --release heic_gainmap_independent_audit -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn heic_gainmap_independent_audit() {
        let sample_path =
            std::env::var("RIVIV_HEIC_HDR_SAMPLE").expect("RIVIV_HEIC_HDR_SAMPLE must be set");
        let bytes = std::fs::read(&sample_path).expect("read HDR sample");
        let term = AtomicBool::new(false);
        let outcome =
            decode_still_with_hdr(&bytes, 256 * 1024 * 1024, 2.2, &term).expect("decode_still");
        let HeicOutcome::Decoded(img) = outcome else {
            panic!("expected Decoded");
        };
        let gm = img.gain_map.as_ref().expect("expected gain_map");
        let m = &gm.metadata;
        let ch0 = m.channel(0);
        println!(
            "[AUDIT-META] base={}x{} gain={}x{} is_multi={} use_base_cs={} base_hr={:.6} alt_hr={:.6} min={:.6} max={:.6} gamma={:.6} k_base={:.6} k_alt={:.6} alt_prim={:?} tmap_tr={} icc_len={:?} base_cicp=({}/{}/{}/full={})",
            img.width,
            img.height,
            gm.width,
            gm.height,
            m.is_multichannel,
            m.use_base_colour_space,
            m.base_hdr_headroom.value(),
            m.alternate_hdr_headroom.value(),
            ch0.gain_map_min.value(),
            ch0.gain_map_max.value(),
            ch0.gamma.value(),
            ch0.base_offset.value(),
            ch0.alternate_offset.value(),
            gm.alt_primaries,
            gm.tmap_transforms.len(),
            img.icc.as_ref().map(Vec::len),
            img.base_cicp.primaries,
            img.base_cicp.transfer,
            img.base_cicp.matrix,
            img.base_cicp.full_range,
        );

        // 1. Gain plane stats (in log2 stops).
        if let GainPlane::Mono(gbuf) = &gm.plane {
            let mut sorted = gbuf.clone();
            sorted.sort_by(|a, b| a.total_cmp(b));
            let n = sorted.len();
            let q = |p: f64| sorted[((n - 1) as f64 * p).round() as usize];
            let gt001 = sorted.iter().filter(|&&v| v > 0.01).count();
            let gt05 = sorted.iter().filter(|&&v| v > 0.5).count();
            let gt10 = sorted.iter().filter(|&&v| v > 1.0).count();
            println!(
                "[AUDIT-GAIN] n={n} min={:.4} p10={:.4} p50={:.4} p90={:.4} p95={:.4} p99={:.4} max={:.4} gt0.01={:.2}% gt0.5={:.2}% gt1.0={:.2}%",
                sorted[0],
                q(0.10),
                q(0.50),
                q(0.90),
                q(0.95),
                q(0.99),
                sorted[n - 1],
                100.0 * gt001 as f64 / n as f64,
                100.0 * gt05 as f64 / n as f64,
                100.0 * gt10 as f64 / n as f64,
            );
        }

        // 2. Compare raw decoded base Rgba8 vs WCS prepare_for_hdr -> apply_bgr16 (Display P3 -> Display P3).
        let HeicPixels::Rgba8(raw_rgba) = &img.pixels else {
            panic!("expected 8-bit base");
        };
        let mut raw_lin_y = Vec::with_capacity((img.width * img.height) as usize);
        for px in raw_rgba.as_chunks::<4>().0 {
            let r = crate::pixels::srgb_decode(f32::from(px[0]) / 255.0);
            let g = crate::pixels::srgb_decode(f32::from(px[1]) / 255.0);
            let b = crate::pixels::srgb_decode(f32::from(px[2]) / 255.0);
            // Display P3 luminance weights (Y row of P3->XYZ): 0.22897, 0.69174, 0.07929
            raw_lin_y.push(0.22897 * r + 0.69174 * g + 0.07929 * b);
        }
        raw_lin_y.sort_by(|a, b| a.total_cmp(b));
        let rn = raw_lin_y.len();
        let rq = |p: f64| raw_lin_y[((rn - 1) as f64 * p).round() as usize];
        println!(
            "[AUDIT-RAW-BASE] linP3_Y p10={:.4} p50={:.4} p90={:.4} p95={:.4} p99={:.4} max={:.4}",
            rq(0.10),
            rq(0.50),
            rq(0.90),
            rq(0.95),
            rq(0.99),
            raw_lin_y[rn - 1],
        );

        let icc = img.icc.as_ref().expect("expected ICC");
        let plan = crate::icm::prepare_for_hdr(icc.clone(), "audit").expect("prepare_for_hdr");
        let crate::icm::HdrIccPlan::Transform(t) = plan else {
            panic!("expected Transform");
        };
        let bgr16 = t
            .apply_bgr16(img.width, img.height, crate::icm::FrameSrc::Rgba8(raw_rgba))
            .expect("apply_bgr16");
        let mut max_diff_8 = 0.0f64;
        let mut sum_diff_8 = 0.0f64;
        let mut signed_sum_8 = 0.0f64;
        let mut bgr16_max = 0u16;
        for (raw, bgr) in raw_rgba
            .as_chunks::<4>()
            .0
            .iter()
            .zip(bgr16.as_chunks::<3>().0)
        {
            let r16 = f64::from(bgr[2]) / 257.0;
            let g16 = f64::from(bgr[1]) / 257.0;
            let b16 = f64::from(bgr[0]) / 257.0;
            bgr16_max = bgr16_max.max(bgr[0]).max(bgr[1]).max(bgr[2]);
            for (a, b) in [
                (r16, f64::from(raw[0])),
                (g16, f64::from(raw[1])),
                (b16, f64::from(raw[2])),
            ] {
                let d = a - b;
                signed_sum_8 += d;
                let ad = d.abs();
                sum_diff_8 += ad;
                if ad > max_diff_8 {
                    max_diff_8 = ad;
                }
            }
        }
        let samples = (img.width as f64) * (img.height as f64) * 3.0;
        println!(
            "[AUDIT-WCS-P3] dst_wide={} bgr16_max={bgr16_max} vs_raw_8bit(mean_abs={:.4}, mean_signed={:+.4}, max_abs={:.4})",
            t.destination_is_wide(),
            sum_diff_8 / samples,
            signed_sum_8 / samples,
            max_diff_8,
        );

        // 3. Reconstructed HDR linear Y vs base linear Y at headroom=2.100 stops (W≈0.977)
        //    and headroom=2.200 stops (W=1.0).
        for hr in [1.0f64, 2.100, 2.200] {
            let w_val = m.weight(hr);
            let (_, _, halves) = apply_iso21496_gain_map_to_scrgb_f16(
                img.width,
                img.height,
                BaseLinearInput::Bgr16(&bgr16),
                12,
                13,
                gm,
                hr,
            )
            .expect("apply gain map");
            let mut hdr_y = Vec::with_capacity((img.width * img.height) as usize);
            for px in halves.as_chunks::<4>().0 {
                let r = crate::pixels::f16_bits_to_f32(px[0]);
                let g = crate::pixels::f16_bits_to_f32(px[1]);
                let b = crate::pixels::f16_bits_to_f32(px[2]);
                hdr_y.push(0.2126 * r + 0.7152 * g + 0.0722 * b);
            }
            hdr_y.sort_by(|a, b| a.total_cmp(b));
            let n = hdr_y.len();
            let q = |p: f64| hdr_y[((n - 1) as f64 * p).round() as usize];
            let gt1 = hdr_y.iter().filter(|&&v| v > 1.005).count();
            let gt2 = hdr_y.iter().filter(|&&v| v > 2.0).count();
            println!(
                "[AUDIT-HDR] hr={hr:.3} W={w_val:.4} relY(p10={:.4},p50={:.4},p90={:.4},p95={:.4},p99={:.4},max={:.4}) gt1.0={:.2}% gt2.0={:.2}%",
                q(0.10),
                q(0.50),
                q(0.90),
                q(0.95),
                q(0.99),
                hdr_y[n - 1],
                100.0 * gt1 as f64 / n as f64,
                100.0 * gt2 as f64 / n as f64,
            );
        }
    }
}
