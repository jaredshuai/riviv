//! The D2D render stack (#80, ADR 0002 D4/D5/D8; #90 makes it the ONLY
//! render arm): one [`GpuStack`]
//! owns every device-dependent object — D3D11 device, DXGI swapchain on
//! the `riviv_view` child, D2D factory/device/device-context, the target
//! bitmap (the swapchain's back buffer) and the uploaded frame bitmap —
//! they live and die together (field order IS the drop order; the
//! windows-rs COM wrappers Release in declaration order).
//!
//! The paint is message-driven (ADR 0002 D8): WM_PAINT →
//! BeginPaint → BeginDraw → Clear → DrawBitmap → EndDraw → Present(0,0)
//! → EndPaint. The 1:1 five-piece (ADR 0002 D6) is enforced here: unit
//! mode PIXELS set once at build, NO SetTransform call anywhere in the
//! arm (identity audit — grep-provable), exact i32 rects (the giant tile
//! path's DRAWN rects are sub-pixel f32 by design — see tile.rs; the CLIPS
//! stay integer), every surface
//! `B8G8R8A8_UNORM` (never `_SRGB`), and the per-draw interpolation mode
//! from [`d2d_interp_mode`].
//!
//! The frame source is the CPU master (`PixelFrame`, #76): uploads copy
//! the master's bytes straight into a D2D bitmap keyed by
//! (frame_gen, level, w, h) — device-loss recovery re-uploads without a
//! re-decode. The failure chain (#90) is hardware-D2D → WARP → fatal:
//! device losses feed the rebuild ladder inside the paint, every
//! non-recoverable verdict defers its fatal to after the paint borrow
//! drops (`window.rs` checks `gpu_pending_fatal`) — there is no GDI
//! session to fall back to anymore.

use std::mem::ManuallyDrop;
use std::sync::OnceLock;

use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{HRESULT, s, w};

/// Opt-in runtime HDR/presentation diagnostic verbosity (`RIVIV_HDR_DIAG`):
/// - `0` (default, unset): completely silent, zero extra work.
/// - `1`: concise anonymized stage/swapchain/Present trace on stderr (no file
///   paths, pixel contents, or user metadata).
/// - `2`: also performs a read-only backbuffer luminance quantile summary right
///   before real `Present(0,0)` on initial/changed frames (no extra redraw).
pub(crate) fn hdr_diag_level() -> u8 {
    static LEVEL: OnceLock<u8> = OnceLock::new();
    *LEVEL.get_or_init(|| match std::env::var("RIVIV_HDR_DIAG").ok().as_deref() {
        Some("2") => 2,
        Some("1") => 1,
        _ => 0,
    })
}

/// Opt-in read-only SDR comparison override (`RIVIV_HDR_DISABLE=1`):
/// when set, forces gain-map HDR headroom to `0.0` so a user or QA run can
/// compare the exact same gain-map HEIC in SDR base mode vs HDR mode in
/// normal windows without touching config, UI, or dependencies. Unset by
/// default (zero overhead).
pub(crate) fn hdr_disable_override() -> bool {
    static DISABLE: OnceLock<bool> = OnceLock::new();
    *DISABLE.get_or_init(|| std::env::var("RIVIV_HDR_DISABLE").ok().as_deref() == Some("1"))
}

/// Dynamically resolve `CreateDXGIFactory1` from `dxgi.dll` without adding a
/// static `dxgi.dll` import (S1 floor / zero-new-DLL discipline). Called only
/// when the D3D11 device's parent `IDXGIFactory1::IsCurrent()` turns `FALSE`
/// (e.g. after laptop brightness / power / HDR toggle changes) so
/// `IDXGIOutput6::GetDesc1()` never returns stale `MaxLuminance`.
fn create_fresh_dxgi_factory1() -> Option<IDXGIFactory1> {
    type CreateFactoryFn =
        unsafe extern "system" fn(*const GUID, *mut *mut core::ffi::c_void) -> HRESULT;
    static FN: OnceLock<Option<CreateFactoryFn>> = OnceLock::new();
    let create_fn = (*FN.get_or_init(|| {
        // SAFETY: load-only call with a static system DLL name; handle is
        // intentionally leaked for the process lifetime so the resolved
        // function pointer remains valid (same pattern as display_profile.rs).
        let Ok(dxgi) = (unsafe { LoadLibraryW(w!("dxgi.dll")) }) else {
            return None;
        };
        // SAFETY: `dxgi` is live for the process lifetime; static ASCII symbol.
        let addr = unsafe { GetProcAddress(dxgi, s!("CreateDXGIFactory1")) }?;
        // SAFETY: matches the documented Win32 `CreateDXGIFactory1` ABI.
        Some(unsafe {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, CreateFactoryFn>(addr)
        })
    }))?;
    let mut raw: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: `IDXGIFactory1::IID` and `raw` are valid pointers; on S_OK
    // DXGI hands us one owned COM reference to an `IDXGIFactory1`.
    let hr = unsafe { create_fn(&IDXGIFactory1::IID, &mut raw) };
    if hr.is_ok() && !raw.is_null() {
        // SAFETY: `raw` is a fresh owned `IDXGIFactory1` COM pointer from `CreateDXGIFactory1`.
        Some(unsafe { IDXGIFactory1::from_raw(raw) })
    } else {
        None
    }
}

use windows::Win32::Foundation::{D2DERR_RECREATE_TARGET, GetLastError, HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::D2D1_COMPOSITE_MODE_SOURCE_OVER;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_RECT_U, D2D_SIZE_U, D2D1_ALPHA_MODE_IGNORE, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    CLSID_D2D1ColorManagement, CLSID_D2D1ColorMatrix, CLSID_D2D1Contrast, CLSID_D2D1Sharpen,
    D2D1_ANTIALIAS_MODE_ALIASED, D2D1_BITMAP_OPTIONS, D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
    D2D1_BITMAP_OPTIONS_CPU_READ, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_OPTIONS_TARGET,
    D2D1_BITMAP_PROPERTIES1, D2D1_COLOR_SPACE_CUSTOM, D2D1_COLOR_SPACE_SCRGB,
    D2D1_COLOR_SPACE_SRGB, D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_INTERPOLATION_MODE, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
    D2D1_INTERPOLATION_MODE_LINEAR, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
    D2D1_MAP_OPTIONS_READ, D2D1_PRIMITIVE_BLEND_COPY, D2D1_PROPERTY_TYPE_BOOL,
    D2D1_PROPERTY_TYPE_COLOR_CONTEXT, D2D1_PROPERTY_TYPE_ENUM, D2D1_PROPERTY_TYPE_FLOAT,
    D2D1_PROPERTY_TYPE_MATRIX_5X4, D2D1_UNIT_MODE_PIXELS, D2D1CreateFactory, ID2D1Bitmap,
    ID2D1ColorContext, ID2D1Device, ID2D1DeviceContext, ID2D1Effect, ID2D1Factory1, ID2D1Image,
    ID2D1RenderTarget,
};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_DRIVER_INTERNAL_ERROR,
    DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT,
    DXGI_QUERY_VIDEO_MEMORY_INFO, DXGI_SCALING_NONE, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter3, IDXGIDevice,
    IDXGIFactory1, IDXGIFactory2, IDXGIOutput6, IDXGISurface, IDXGISwapChain1, IDXGISwapChain3,
};
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, HMONITOR, PAINTSTRUCT, ValidateRect};
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetParent, IsIconic};
use windows::core::{GUID, Interface};

use crate::config::RendererKind;
use crate::paint::scene_rect;
use crate::transform_stage::{
    Backend, ContentSpace, DisplayArm, EffectChain, OutputSurface, PassShape,
};
use crate::window::{fatal, state_of};

// ---------------------------------------------------------------------------
// Pure decisions (design §11's unit-test list) — no windows calls below
// them on these paths.
// ---------------------------------------------------------------------------

/// The runtime failure ladder's sliding window (design §7).
pub(crate) const FAILURE_WINDOW_MS: u32 = 10_000;

/// The verdict after recording one device-loss timestamp (design §7):
/// `None` = rebuild the same kind, `Escalate` = switch to WARP (the
/// permanent software fallback), `Fatal` = WARP failed 3-in-10s too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureVerdict {
    None,
    Escalate,
    Fatal,
}

/// Slide the 10s window over the failure timestamps: prune entries older
/// than the window, record `now_ms`, and fire on the third failure INSIDE
/// the window — clearing the list (the escalation starts its own count).
/// The verdict's Fatal tier only fires when the stack is already WARP.
/// Timestamps are GetTickCount's native u32 ms domain: the wrapping
/// subtraction IS the C DWORD arithmetic (a wrap at 2^32 measures
/// normally, exactly like `handoff_add_mode`'s tick delta).
pub(crate) fn failure_window(
    now_ms: u32,
    already_warp: bool,
    failures: &mut Vec<u32>,
) -> FailureVerdict {
    failures.retain(|&t| now_ms.wrapping_sub(t) < FAILURE_WINDOW_MS);
    failures.push(now_ms);
    if failures.len() < 3 {
        return FailureVerdict::None;
    }
    failures.clear();
    if already_warp {
        FailureVerdict::Fatal
    } else {
        FailureVerdict::Escalate
    }
}

/// The consecutive-prepare-failure count that escalates (#90, landing #82
/// PR #91's AI3 handoff): a driver that keeps failing `CreateBitmap`
/// WITHOUT reporting device loss would otherwise blank the frame and
/// retry forever — letterbox on screen, stderr every paint. Three
/// consecutive failures are fed into the device-loss ladder instead,
/// which reuses the existing bounded escalation (rebuild same kind →
/// 3-in-10s → WARP → WARP failing 3-in-10s → deferred fatal).
pub(crate) const PREPARE_ESCALATION_FAILURES: u32 = 3;

/// Whether `consecutive_failures` prepare failures in a row warrant
/// feeding the device-loss ladder: fewer than
/// [`PREPARE_ESCALATION_FAILURES`] keeps blanking this frame (a single
/// transient upload failure must not tear the stack down); reaching the
/// threshold makes the caller return `PaintOutcome::DeviceLost` after
/// the blank present, so the same ladder (and its 3-in-10s window on the
/// window state) governs the escalation and the eventual fatal. A plain
/// bool, deliberately NOT `FailureVerdict` (external review AI2 P3): the
/// enum's `Escalate` means "switch to WARP" in `failure_window`'s
/// domain, while this call only says "report DeviceLost" — an enum
/// reuse would invite a future caller to read WARP semantics into it.
/// Pure, like [`failure_window`].
pub(crate) fn prepare_escalates(consecutive_failures: u32) -> bool {
    consecutive_failures >= PREPARE_ESCALATION_FAILURES
}

/// The #81 full filter table (ADR 0002 D6): a 1:1 render is NEAREST
/// unconditionally (the pixel-exact contract); a shrink follows
/// `shrink_blit_mode`, a magnify follows `mag_filter` — the same
/// 0=Nearest/1=Linear ini tiers the GDI arms read (config.c:41-42), but
/// the D2D arm renders the shrink Linear tier as HIGH_QUALITY_CUBIC: a
/// prefiltered cubic beats GDI HALFTONE on strong downscales (recorded as
/// a README Differences item; the ini tier's user-visible name stays
/// "Linear").
pub(crate) fn d2d_interp_mode(
    is_1x1: bool,
    shrink_linear: bool,
    mag_linear: bool,
    shrinking: bool,
) -> D2D1_INTERPOLATION_MODE {
    if is_1x1 {
        D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR
    } else if shrinking {
        if shrink_linear {
            D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC
        } else {
            D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR
        }
    } else if mag_linear {
        D2D1_INTERPOLATION_MODE_LINEAR
    } else {
        D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR
    }
}

/// The per-level CPU source a frame's uploads read from: level 0 is the
/// master itself (no copy), deeper levels are the [`crate::mip::LevelCache`]
/// box-downscales. `gpu.rs` never owns CPU pixels — the window state does,
/// and hands them in per paint (so a device rebuild re-uploads without a
/// re-decode, and a new image drops the levels with its frame).
pub(crate) trait LevelSource {
    /// The (width, height, pixel bytes) of `level`, building it on demand
    /// (and caching it). The byte width is the master's content space's
    /// own (#142: 4 bytes per pixel Srgb, 8 for the f16 halves) — the
    /// consumers branch on the same space the keys carry. `None` =
    /// refused (over the CPU budget).
    fn level(&mut self, level: u32) -> Option<(u32, u32, &[u8])>;

    /// The CPU bytes this source is holding right now — the ledger's
    /// `cpu_source` class.
    fn cpu_bytes(&self) -> u64;

    /// Rebind to the frame about to draw — its generation AND its content
    /// space (#141) — dropping any cached level of a previous frame (see
    /// [`crate::mip::LevelCache::rebind`]).
    fn rebind(&mut self, frame_gen: u64, content_space: ContentSpace);

    /// Levels built so far (each is a full source pass) — the ledger's
    /// `mip_builds`, and the evidence line's proof that a giant's overview
    /// was really computed.
    fn level_builds(&self) -> u64;
}

/// The master + level cache pair the window state hands the D2D arm
/// ([`LevelSource`] over `Surface::master()` and `WindowState::levels`).
/// A window with no image yet has `master: None`; the frame is blank then,
/// so only the level cache's bytes are countable.
pub(crate) struct MasterLevels<'a> {
    pub(crate) master: Option<&'a crate::pixels::PixelFrame>,
    pub(crate) cache: &'a mut crate::mip::LevelCache,
    /// The generation the cache's levels belong to (a new frame clears
    /// them: they were built from the previous frame's pixels).
    pub(crate) frame_gen: u64,
}

impl LevelSource for MasterLevels<'_> {
    fn level(&mut self, level: u32) -> Option<(u32, u32, &[u8])> {
        let master = self.master?;
        if level == 0 {
            return Some((master.width, master.height, &master.pixels));
        }
        self.cache.get_or_build(
            level,
            master.width,
            master.height,
            self.frame_gen,
            master.content_space,
            &master.pixels,
        )
    }

    fn cpu_bytes(&self) -> u64 {
        self.master.map_or(0, |m| m.pixels.len() as u64) + self.cache.bytes()
    }

    fn level_builds(&self) -> u64 {
        self.cache.builds
    }

    fn rebind(&mut self, frame_gen: u64, content_space: ContentSpace) {
        self.frame_gen = frame_gen;
        self.cache.rebind(frame_gen, content_space);
    }
}

/// The letterbox background as a D2D color: u8/255 into the UNORM pipeline
/// rounds back to the same byte on write (f32's 24-bit mantissa keeps the
/// relative error under 2⁻²³ — the byte-exact letterbox argument, design
/// §4), and alpha 1.0 writes 255.
pub(crate) fn bg_color_f(bg: [u8; 3]) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: f32::from(bg[0]) / 255.0,
        g: f32::from(bg[1]) / 255.0,
        b: f32::from(bg[2]) / 255.0,
        a: 1.0,
    }
}

/// The letterbox background as a D2D color, per FACE (P-C probe: D2D
/// writes LINEAR values into an FP16 scRGB-declared target, and the DWM
/// maps them with the exact sRGB OETF — so writing sRGB code values
/// directly would show a washed-out, too-bright letterbox). The legacy
/// arm is [`bg_color_f`] verbatim (code values, as always); the AC arm
/// runs each channel through `srgb_decode` (the same curve the P3 seam
/// uses), alpha 1.0. Only ever consumed by the direct passes' Clear —
/// the effect phase-1 intermediate clear stays CODE VALUES (the
/// intermediate is an ordinary f16 bitmap the effect re-interprets
/// through its color contexts).
pub(crate) fn bg_color_f_for_face(bg: [u8; 3], face: OutputSurface) -> D2D1_COLOR_F {
    match face {
        OutputSurface::Legacy => bg_color_f(bg),
        OutputSurface::AcScRgb => D2D1_COLOR_F {
            r: crate::pixels::srgb_decode(f32::from(bg[0]) / 255.0),
            g: crate::pixels::srgb_decode(f32::from(bg[1]) / 255.0),
            b: crate::pixels::srgb_decode(f32::from(bg[2]) / 255.0),
            a: 1.0,
        },
    }
}

/// Face-corrected direct Clear color scaled by the OS SDR white level when
/// presenting on an HDR-active `AcScRgb` surface (`hdr_white_mscale` in
/// `1000..=20_000`). On `Legacy`, ACM-SDR (`hdr_white_mscale == 0`), or 80-nit
/// HDR (`1000`), matches [`bg_color_f_for_face`] verbatim; alpha stays `1.0`.
pub(crate) fn bg_color_f_for_face_scaled(
    bg: [u8; 3],
    face: OutputSurface,
    hdr_white_mscale: u16,
) -> D2D1_COLOR_F {
    let mut c = bg_color_f_for_face(bg, face);
    if face == OutputSurface::AcScRgb
        && let Some(scale) = hdr_sdr_white_scale_from_mscale(hdr_white_mscale)
    {
        c.r *= scale;
        c.g *= scale;
        c.b *= scale;
    }
    c
}

/// Phase-1 intermediate Clear color for two-stage passes:
/// - `DisplayArm::ScRgbDirect` composites in LINEAR light relative to user
///   SDR white (Phase 2 is a pure linear `CLSID_D2D1ColorMatrix` scale by
///   `sdr_white_nits / 80.0`, no `ColorManagement`), so the background must
///   be sRGB-decoded (`bg_color_f_for_face(bg, AcScRgb)`), matching OS SDR
///   desktop white/gray after the single linear scale.
/// - Every other two-stage arm (`SrgbToDisplay`, `P3To*`, `Direct+chain`)
///   composites in gamma-encoded sRGB code values (`bg_color_f`), unchanged.
pub(crate) fn intermediate_clear_color(bg: [u8; 3], arm: DisplayArm) -> D2D1_COLOR_F {
    match arm {
        DisplayArm::ScRgbDirect => bg_color_f_for_face(bg, OutputSurface::AcScRgb),
        _ => bg_color_f(bg),
    }
}

/// Validate and convert the HDR white-level multiplier (milli-units of 80 nits,
/// `1000..=20_000`) into the linear scRGB scale factor (`sdr_white_nits / 80.0`).
/// Returns `None` for invalid/zero white levels so the HDR arm never scales by
/// zero or bogus driver data.
pub(crate) fn hdr_sdr_white_scale_from_mscale(mscale: u16) -> Option<f32> {
    if (crate::display_profile::MIN_VALID_SDR_WHITE_MSCALE
        ..=crate::display_profile::MAX_VALID_SDR_WHITE_MSCALE)
        .contains(&mscale)
    {
        Some(f32::from(mscale) / 1000.0)
    } else {
        None
    }
}

/// 5×4 `D2D1_MATRIX_5X4_F` (row-major `[f32; 20]`) that scales linear RGB by
/// `scale = sdr_white_nits / 80.0` for Windows HDR scRGB presentation while
/// leaving alpha strictly unscaled (`A' = 1.0 * A`, bias = `0`).
pub(crate) fn hdr_white_scale_matrix_5x4(scale: f32) -> [f32; 20] {
    [
        scale, 0.0, 0.0, 0.0, // R' = scale * R
        0.0, scale, 0.0, 0.0, // G' = scale * G
        0.0, 0.0, scale, 0.0, // B' = scale * B
        0.0, 0.0, 0.0, 1.0, // A' = A (unscaled)
        0.0, 0.0, 0.0, 0.0, // bias = 0
    ]
}

/// The backend label (About line / status-bar suffix / stderr breadcrumbs):
/// the ticket evidence that says WHICH renderer actually drew.
pub(crate) fn backend_label(hardware: bool) -> &'static str {
    if hardware { "d2d/hw" } else { "d2d/warp" }
}

/// The per-paint diagnostics the window state hands the stack (#82's
/// `-tile`): synced on every paint, so a stack built before the switch was
/// applied (a single-instance handoff) still honors it, and clearing it
/// (absent / 0) restores the natural level/tile decision.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Diagnostics {
    /// Force the tiled path with this grid edge in px, bypassing the
    /// single-bitmap shortcut — the smoke's tiled-vs-untiled channel.
    pub(crate) tile_edge: Option<i32>,
}

/// One dump request: the viewport, its background, and the frame to render
/// (its generation, dimensions and content space — #141 — with the plan it
/// was measured for). `frame: None` = the blank letterbox dump.
pub(crate) struct DumpRequest {
    pub(crate) cw: u32,
    pub(crate) ch: u32,
    pub(crate) bg: [u8; 3],
    pub(crate) frame: Option<(u64, u32, u32, ContentSpace)>,
    pub(crate) plan: Option<DrawPlan>,
}

/// The dump channel's readback (#156's dual arms): the legacy face reads
/// back as the 8-bit RGBA the PNG writer takes (the pre-#156 bytes,
/// verbatim); the AC face reads back as the FP16 target's raw LE halves
/// (RGBA order, 8 bytes per pixel — the P-B-probed `CopyFromRenderTarget`
/// on a `R16G16B16A16_FLOAT` staging), the half-exact oracle's input.
pub(crate) enum DumpPixels {
    Rgba8 { w: u32, h: u32, rgba: Vec<u8> },
    ScRgbHalves { w: u32, h: u32, halves: Vec<u16> },
}

/// Everything one D2D frame draws with, gathered from the window state by
/// the caller ([`paint_d2d`] builds it from its own borrow; the dump path
/// receives it pre-built because it runs under the caller's borrow).
#[derive(Debug, Clone, Copy)]
pub(crate) struct DrawPlan {
    pub(crate) bg: [u8; 3],
    pub(crate) dx: i32,
    pub(crate) dy: i32,
    pub(crate) rw: i32,
    pub(crate) rh: i32,
    /// The viewport the frame is drawn into — the giant path's tiling
    /// window ([`tile::visible_dest`] intersects the scene rect with it).
    pub(crate) cw: i32,
    pub(crate) ch: i32,
    pub(crate) interp: D2D1_INTERPOLATION_MODE,
}

/// The L0 pixel-exact predicate (design §4): a render whose size equals
/// the source's on both axes — NEAREST over an exact integer rect, the
/// five-piece's resample-free clause. This is the render arm's single 1:1
/// test on its whole domain (the off-1:1 filter selection is #81's
/// table's surface).
pub(crate) fn one_to_one_render(rw: i32, rh: i32, sw: i32, sh: i32) -> bool {
    rw == sw && rh == sh
}

/// Build the plan from the window state — the SAME [`scene_rect`] math
/// the render always runs (design §4's geometry clause), against the
/// master's full-size bitmap: since #81 the single full-resolution source
/// is the only source and the interpolation comes from the #81 full
/// filter table.
pub(crate) fn draw_plan(
    state: &crate::window::WindowState,
    cw: i32,
    ch: i32,
    sw: i32,
    sh: i32,
) -> DrawPlan {
    let fit = crate::window::fit_policy(state);
    let (dx, dy, rw, rh) = scene_rect(&state.view, fit, cw, ch, sw, sh);
    DrawPlan {
        bg: if state.fullscreen {
            state.config.fullscreen_bg()
        } else {
            state.config.windowed_bg()
        },
        dx,
        dy,
        rw,
        rh,
        cw,
        ch,
        interp: d2d_interp_mode(
            one_to_one_render(rw, rh, sw, sh),
            state.config.shrink_blit_mode == 1,
            state.config.mag_filter == 1,
            rw < sw || rh < sh,
        ),
    }
}

/// The WM_PAINT outcome the router (`window.rs paint_view`) resolves after
/// the paint's state borrow has dropped.
pub(crate) enum PaintOutcome {
    /// Rendered (or blank-letterboxed) and presented.
    Painted,
    /// EndDraw or Present reported DEVICE LOSS — the failure ladder decides
    /// (rebuild same kind → 3-in-10s escalate to WARP → deferred fatal).
    /// A prepare path that failed three times in a row reports this too
    /// (see [`prepare_escalates`]): the ladder's rebuild/re-escalation is the
    /// bounded response to a driver that keeps refusing uploads.
    DeviceLost,
    /// The display-segment effect failed this frame (#130's quality
    /// ratchet, NOT the device ladder): the effect graph's construction
    /// or the two-phase draw hit a non-loss error while the effect was
    /// in the path. The frame is NOT presented; the caller feeds the
    /// session's consecutive-failure counter (three latches the segment
    /// off — `transform_stage::stage_degrades`), which is the bounded
    /// response to a driver/profile quirk the LADDER must not fire on.
    DisplayEffectFailed,
    /// A NON-loss failure the ladder cannot fix (a deterministic error:
    /// `D2DERR_NOT_SUPPORTED`, Present `INVALID_CALL` after a bad resize …).
    /// Escalating these would rebuild the same broken stack forever — and
    /// since #90 there is no GDI session to degrade to either: the caller
    /// tears the stack down, latches `gpu_pending_fatal` and the deferred
    /// fatal fires after the paint borrow drops (ADR 0001: a renderer that
    /// cannot draw deterministically is system-level, not user-level).
    Unrecoverable { hr: i32 },
}

/// A draw-pass failure, split by WHO owns the recovery (#130, widened by
/// #156's D6 ladders): a `Renderer` error takes the existing two-way
/// classification (device loss → the ladder; anything else → the
/// deferred fatal), an `Effect` error came from inside the two-phase
/// effect path — a non-loss refusal of the graph itself, which the
/// session's per-class ratchets own, never the ladder — and
/// `EffectNotBuilt` marks the WIDE arms' graph-construction failure: no
/// draw happened at all (no present, never a direct passthrough), the
/// failure detail is already recorded with its class.
#[derive(Debug)]
enum DrawFailure {
    Renderer(windows::core::Error),
    Effect(windows::core::Error),
    EffectNotBuilt,
}

impl DrawFailure {
    /// The two-phase pass's own rule: device loss is the LADDER's
    /// signal wherever it happens (the whole device is going away — the
    /// effect graph dies with the rebuild anyway); every other error
    /// inside the effect path is the ratchet's.
    fn classify(e: windows::core::Error) -> Self {
        if is_device_loss(e.code()) {
            DrawFailure::Renderer(e)
        } else {
            DrawFailure::Effect(e)
        }
    }
}

impl std::fmt::Display for DrawFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DrawFailure::Renderer(e) | DrawFailure::Effect(e) => write!(f, "{e}"),
            DrawFailure::EffectNotBuilt => write!(f, "the effect graph did not build"),
        }
    }
}

/// The one HRESULT table every failure path shares (external review AI2
/// P1): a code
/// is DEVICE LOSS when a same-spec rebuild can plausibly fix it — the
/// documented loss codes plus `DRIVER_INTERNAL_ERROR`, which the D3D11
/// samples treat as device-gone. Everything else that FAILS is
/// deterministic trouble the ladder cannot outlive. `DXGI_STATUS_OCCLUDED`
/// is a SUCCESS code and never reaches here.
pub(crate) fn is_device_loss(hr: windows::core::HRESULT) -> bool {
    hr == DXGI_ERROR_DEVICE_REMOVED
        || hr == DXGI_ERROR_DEVICE_RESET
        || hr == DXGI_ERROR_DRIVER_INTERNAL_ERROR
        || hr == D2DERR_RECREATE_TARGET
}

/// The one output-surface format per face (five-piece #3, ADR 0003 D3
/// plus ADR 0004 D3's dual arms): the LEGACY face keeps the frozen
/// `B8G8R8A8_UNORM` — never `_SRGB` — while the AC face's swapchain and
/// everything drawn INTO it is `R16G16B16A16_FLOAT`, the FP16 scRGB
/// declaration (P-C probe: FP16 swapchain + `SetColorSpace1(scRGB)`
/// first-try, SDR white drift-free). The f16 master's quantize to 8-bit
/// stays the composite's job on the legacy face; the AC face needs no
/// quantize at all (halves in, halves out).
const SWAPCHAIN_FORMAT: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;
/// The AC face's own format (ADR 0004 D3): linear scRGB FP16, the
/// `DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709` declaration's container.
const AC_SWAPCHAIN_FORMAT: DXGI_FORMAT = DXGI_FORMAT_R16G16B16A16_FLOAT;

/// The swapchain format of an output face — the pure dispatch behind
/// `create`/`resize`'s dual arms. The legacy arm is the frozen pre-#156
/// constant, byte-for-byte; the AC arm is the FP16 declaration.
pub(crate) fn face_format(face: OutputSurface) -> DXGI_FORMAT {
    match face {
        OutputSurface::Legacy => SWAPCHAIN_FORMAT,
        OutputSurface::AcScRgb => AC_SWAPCHAIN_FORMAT,
    }
}

/// The upload/composite-input format for a master's content space — the
/// pure dispatch table behind the f16 upload arm (#143, ADR 0003 D6
/// entry 4): `Srgb` keeps the 8-bit era's `B8G8R8A8_UNORM` arm
/// byte-for-byte, while `F16Srgb`'s halves memory layout (RGBA half LE,
/// tightly packed, top-down) is byte-identical to what
/// `R16G16B16A16_FLOAT` describes — the upload is a zero-conversion
/// memcpy, no quantize (the output surface stays frozen, see
/// [`SWAPCHAIN_FORMAT`]; the #137 probe proved CreateBitmap + DrawBitmap
/// on this format into a BGRA8 target). #154: the wide container's
/// `F16P3` master carries the SAME halves layout (ADR 0004 D2 — 8 B/px,
/// the #144 budgets hold), so it rides the f16 arm verbatim; the
/// swapchain's own dual arms are #156's scope, `SWAPCHAIN_FORMAT` above
/// stays the one legacy face.
fn upload_format(space: ContentSpace) -> DXGI_FORMAT {
    match space {
        ContentSpace::Srgb => DXGI_FORMAT_B8G8R8A8_UNORM,
        ContentSpace::F16Srgb | ContentSpace::F16P3 | ContentSpace::F16ScRgbHdr => {
            DXGI_FORMAT_R16G16B16A16_FLOAT
        }
    }
}

/// The bytes per pixel of [`upload_format`]'s layout — the pitch math's
/// input (4 for BGRA8, 8 for the half quadruple; `F16P3` and
/// `F16ScRgbHdr` share the half-quadruple layout).
fn upload_bpp(space: ContentSpace) -> u32 {
    match space {
        ContentSpace::Srgb => 4,
        ContentSpace::F16Srgb | ContentSpace::F16P3 | ContentSpace::F16ScRgbHdr => 8,
    }
}

// ---------------------------------------------------------------------------
// The stack
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// The display segment's D2D ColorManagement effect (#130, M8-3): the one
// post-composition viewport pass (AI1's ruling — never per-tile) that the
// transform table's GpuEffect cell drives on hardware.
// ---------------------------------------------------------------------------

// The ColorManagement effect's property indices and enum values are NOT in
// windows-rs 0.62 — transcribed from the installed SDK 10.0.26100.0
// d2d1effects.h lines 791-860 (the #127 AcState precedent: the docs page
// is unreliable, the header transcription is pinned here and each value
// is exercised by the smoke that runs the real effect).
/// `D2D1_COLORMANAGEMENT_PROP_SOURCE_COLOR_CONTEXT = 0`
const D2D1_COLORMANAGEMENT_PROP_SOURCE_COLOR_CONTEXT: u32 = 0;
/// `D2D1_COLORMANAGEMENT_PROP_SOURCE_RENDERING_INTENT = 1`
const D2D1_COLORMANAGEMENT_PROP_SOURCE_RENDERING_INTENT: u32 = 1;
/// `D2D1_COLORMANAGEMENT_PROP_DESTINATION_COLOR_CONTEXT = 2`
const D2D1_COLORMANAGEMENT_PROP_DESTINATION_COLOR_CONTEXT: u32 = 2;
/// `D2D1_COLORMANAGEMENT_PROP_DESTINATION_RENDERING_INTENT = 3`
const D2D1_COLORMANAGEMENT_PROP_DESTINATION_RENDERING_INTENT: u32 = 3;
/// `D2D1_COLORMANAGEMENT_PROP_ALPHA_MODE = 4`
const D2D1_COLORMANAGEMENT_PROP_ALPHA_MODE: u32 = 4;
/// `D2D1_COLORMANAGEMENT_PROP_QUALITY = 5`
const D2D1_COLORMANAGEMENT_PROP_QUALITY: u32 = 5;
/// `D2D1_COLORMANAGEMENT_RENDERING_INTENT_RELATIVE_COLORIMETRIC = 1`
/// (D8-1: the effect's PERCEPTUAL default is overridden on BOTH ends to
/// match Stage 1 and the pinned policy — in-gamut colors land
/// byte-accurate and the equivalence gates stay meaningful).
const D2D1_COLORMANAGEMENT_RENDERING_INTENT_RELATIVE_COLORIMETRIC: u32 = 1;
/// `D2D1_COLORMANAGEMENT_ALPHA_MODE_PREMULTIPLIED = 1` (note: NOT 0 —
/// the enum starts at 1; D2D render targets are premultiplied and the
/// composite's opaque background keeps alpha at 1 everywhere).
const D2D1_COLORMANAGEMENT_ALPHA_MODE_PREMULTIPLIED: u32 = 1;
/// `D2D1_COLORMANAGEMENT_QUALITY_BEST = 2` (matches
/// `transform_stage::RenderQuality::Best`; a future NORMAL decision
/// re-keys the output identity through the fingerprint's policy term).
const D2D1_COLORMANAGEMENT_QUALITY_BEST: u32 = 2;

/// `D2D1_SHARPEN_PROP_SHARPNESS = 0` (d2d1effects_2.h:271-285 — the #130
/// transcribe-from-the-header precedent; the docs effect page is a stub,
/// the domain lives on the ENUM page, see ADR 0006 D6). The value domain
/// is SHARPNESS 0.0–10.0 default 0.0; the config scale is that float
/// domain as the integer 0..=10 (O4=A).
const D2D1_SHARPEN_PROP_SHARPNESS: u32 = 0;
/// `D2D1_SHARPEN_PROP_THRESHOLD = 1` (same header, pinned by test). The
/// domain is 0.0–1.0 default 0.0; the value is PINNED to the default as
/// an internal constant (O6=A — no second knob until a real use case
/// asks for one).
const D2D1_SHARPEN_PROP_THRESHOLD: u32 = 1;

/// `CLSID_D2D1TemperatureTint` — transcribed from d2d1effects_2.h:38
/// (`89176087-8af9-4a08-aeb1-895f38db1766`, the #130 transcribe-from-
/// the-header precedent): windows 0.62.2 binds the sharpen CLSID but
/// NOT this one, while the same header's PROPERTY enum below it IS
/// bound — so only the GUID is hand-carried, pinned against the crate's
/// own export by test (#191). The effect is a Win10 built-in (docs
/// Requirements: min client Windows 10) — no redist, no size-budget
/// question (ADR 0006's dependency reasoning carries over verbatim).
const CLSID_D2D1_TEMPERATURE_TINT: GUID = GUID::from_u128(0x89176087_8af9_4a08_aeb1_895f38db1766);

/// `D2D1_TEMPERATUREANDTINT_PROP_TEMPERATURE = 0` (d2d1effects_2.h:334-
/// 352, the same enum block the crate binds natively — pinned to that
/// export by test). The value domain is TEMPERATURE −1.0..1.0 default
/// 0.0 (the docs ENUM page's Constants table — the effect page is a
/// stub, the same D6 shape as sharpen); the config scale is that float
/// domain as the integer −10..=10, off = 0 (#191).
const D2D1_TEMPERATUREANDTINT_PROP_TEMPERATURE: u32 = 0;
/// `D2D1_TEMPERATUREANDTINT_PROP_TINT = 1` (same header, pinned by
/// test). The domain is −1.0..1.0 default 0.0; the value is PINNED to
/// the default as an internal constant (O6's no-second-knob ruling,
/// sharpen's THRESHOLD precedent — tint stays unexposed until a real
/// use case asks).
const D2D1_TEMPERATUREANDTINT_PROP_TINT: u32 = 1;

/// `D2D1_CONTRAST_PROP_CONTRAST = 0` (d2d1effects_2.h:71-87 — the same
/// header as both prior knives; #193, the chain's third knife). windows
/// 0.62.2 binds this enum AND the effect's CLSID natively — the first
/// knife with NOTHING transcribed — so these locals are aliases pinned
/// against the crate's own exports by test (two independent sources:
/// the SDK header transcription and the crate's metadata). The value
/// domain is CONTRAST −1.0..1.0 default 0.0f, negative reduces /
/// positive increases (the docs ENUM page's Constants table, the D6
/// source-of-truth shape); the config scale is that float domain as
/// the integer −10..=10, off = 0 (the docs default IS the identity).
const D2D1_CONTRAST_PROP_CONTRAST: u32 = 0;
/// `D2D1_CONTRAST_PROP_CLAMP_INPUT = 1` (same header, pinned by test).
/// The domain is BOOL default FALSE; the value is PINNED to the default
/// with an explicit SetValue (O6's no-second-knob ruling — sharpen's
/// THRESHOLD and wb's TINT precedent, no reliance on the driver
/// default).
const D2D1_CONTRAST_PROP_CLAMP_INPUT: u32 = 1;

/// The built effect graph: the intermediate the scene composites into,
/// the chain wired `intermediate → [user effects] → ColorManagement →
/// target` (#183 — the user chain rides BEFORE the ColorManagement
/// effect, so the convolution runs in the master's gamma-like domain on
/// every arm; a Direct-arm chain skips the ColorManagement stage
/// entirely, the chain's tail is the graph's output), and the contexts
/// the ColorManagement stage's properties reference (held so their
/// lifetime is visibly the graph's, though the property system AddRefs
/// them anyway). Everything here is UI-thread only and dies with the
/// stack (or with an intent/chain/size change — `built_for` is what the
/// lazy builder checks).
struct EffectGraph {
    /// The composite surface, TARGET-only (sized to the viewport; the
    /// resize path drops the whole graph and the next paint rebuilds).
    /// Its format follows the master's content space it was built for —
    /// an F16Srgb master's composite input is an f16 bitmap (the
    /// ColorManagement effect internally works at high precision, so the
    /// sRGB→display transform consumes full f16 input instead of
    /// 8-bit-quantized colors — ADR 0003 D4's precision half, landed by
    /// #143), an Srgb master's stays BGRA8 (the 8-bit effect path is
    /// byte-identical). `F16P3` shares the f16 layout (ADR 0004 D2).
    intermediate: ID2D1Image,
    /// The chain's FINAL output (the ColorManagement effect's image where
    /// the arm has one, the user chain's tail otherwise) — what phase 2
    /// draws into the target.
    effect_image: ID2D1Image,
    /// Every effect in the chain, in wiring order (user effects first,
    /// ColorManagement last) — held so their lifetime is visibly the
    /// graph's (each AddRefs its input; the Vec's drop order is the
    /// chain's own order).
    _effects: Vec<ID2D1Effect>,
    _src_ctx: Option<ID2D1ColorContext>,
    _dst_ctx: Option<ID2D1ColorContext>,
    /// The lazy rebuild key: size, master space, arm, effective chain,
    /// AND HDR SDR-white milli-scale (non-zero ONLY on `ScRgbDirect` so
    /// an OS SDR brightness slider change rebuilds the ColorMatrix scale).
    built_for: (u32, u32, ContentSpace, DisplayArm, EffectChain, u16),
}

/// WHO owns a display-segment failure's recovery (#130's narrow ratchet,
/// widened by #156's D6 ladders): `Narrow` feeds the pre-existing sRGB
/// segment ratchet (`stage_latched`), `WideLegacy` the legacy-wide
/// arms' own counter (`wide_effect_failures`, re-deriving to sRGB at
/// the threshold), and `AcFace` the AC surface ratchet (one failure
/// latches the whole AC arm off for the session — the verdict is about
/// the machine, not the frame).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DisplayFailureClass {
    Narrow,
    WideLegacy,
    AcFace,
}

/// The display segment's per-frame application state — the arm the
/// window side wants RIGHT NOW ([`DisplayArm`] plus the profile the
/// effect's destination context loads, `None` where the arm needs no
/// file) and the lazily built graph for it. `None` intent = "not synced
/// yet" — the direct pass, the pre-#156 default. The graph is rebuilt
/// whenever the intent or the target size/space changes, so a rebuild,
/// a resize, or a face/arm flip never reuses a stale graph. The frame's
/// failure rides here as a (class, detail) pair for the DRAIN to feed
/// the right ratchet.
#[derive(Default)]
struct DisplaySegment {
    intent: Option<(DisplayArm, Option<std::path::PathBuf>, u16)>,
    graph: Option<EffectGraph>,
    /// The user display-effect chain (#183): display-only, default EMPTY.
    /// A change re-keys the graph like an intent flip (the lazy builder
    /// compares it in `built_for`); the config-side setter arrives with
    /// the surface ticket (sharpen key + toggle).
    chain: EffectChain,
    /// This frame's effect failure (construction or effect draw),
    /// drained by the paint caller to feed the session ratchets. None on
    /// every clean frame.
    failure: Option<(DisplayFailureClass, String)>,
}

/// The base bitmap's residency key (#141, ADR 0003 D1's upload-key
/// layer): the frame generation, the master content space its bytes
/// belong to, the level, and the level's dimensions. Any term changing
/// re-uploads from the CPU level source. The content-space term keeps a
/// same-session 8-bit/FP16 pair's bitmaps apart — and since #143 the two
/// spaces genuinely own different upload formats (`B8G8R8A8_UNORM` vs
/// `R16G16B16A16_FLOAT`, [`upload_format`]), so one space's resident
/// bitmap could never be mistaken for the other's anyway; the keys never
/// compare equal across spaces, which is what keeps the alternation
/// safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UploadKey {
    pub(crate) frame_gen: u64,
    pub(crate) content_space: ContentSpace,
    pub(crate) level: u32,
    pub(crate) wide: u32,
    pub(crate) high: u32,
}

impl UploadKey {
    /// The pure key construction — every term is a plain copy, so the
    /// residency decision stays a pure comparison ([`GpuStack::ensure_base`]
    /// only equality-checks against the resident key).
    pub(crate) fn new(
        frame_gen: u64,
        content_space: ContentSpace,
        level: u32,
        wide: u32,
        high: u32,
    ) -> Self {
        Self {
            frame_gen,
            content_space,
            level,
            wide,
            high,
        }
    }
}

pub(crate) struct GpuStack {
    // Field order IS the drop order (COM wrappers Release in declaration
    // order, design §3; the Drop impl above enforces the first, critical
    // steps as executable code): the target bitmap (the back buffer's D2D
    // reference — ours plus the context's own, unbound in Drop), the
    // uploaded frame bitmap (no back-buffer reference; Releases by its own
    // COM refcount), then the context, the swapchain, the D2D/DXGI device
    // pair, the factory, the D3D device.
    // Both bitmaps are stored as their PARENT interface (ID2D1Image /
    // ID2D1Bitmap): windows-rs 0.62 generates no CanInto upcasts, so the
    // draw/target params take the exact type — one QI at creation, none per
    // frame.
    target: Option<ID2D1Image>,
    bitmap: Option<ID2D1Bitmap>,
    context: ID2D1DeviceContext,
    /// The context's render-target base, cached because
    /// `PushAxisAlignedClip`/`PopAxisAlignedClip` live there (the device
    /// context inherits them but windows-rs 0.62 generates them on the base
    /// only) — one QI at creation instead of one per tile.
    render_target: ID2D1RenderTarget,
    swapchain: IDXGISwapChain1,
    d2d_device: ID2D1Device,
    dxgi_device: IDXGIDevice,
    factory: ID2D1Factory1,
    d3d_device: ID3D11Device,
    /// The effective backend label (About line / status suffix / stderr).
    pub(crate) backend: &'static str,
    /// The effective backend as the decision-table enum (#183): the label
    /// above is for humans, `pass_shape` reads this one (its WARP row is
    /// #127's inherited exclusion, O3=B).
    backend_kind: Backend,
    /// The largest single bitmap this device can create (runtime query —
    /// never the hardcoded 16384, design §3-6). The giant path reads it
    /// per paint: a level whose dimensions fit is drawn as ONE bitmap, a
    /// larger one is tiled (#82).
    max_bitmap: u32,
    /// The frame residency the base bitmap carries ([`UploadKey`]): a
    /// paint whose key differs re-uploads from the CPU level source (no
    /// re-decode, design §5). #141 added the content-space term.
    uploaded: Option<UploadKey>,
    /// The (frame generation, content space) the tile cache belongs to: a
    /// change to either drops every tile — they can never be drawn again
    /// (#141: the space joins the generation, the way LevelCache rebinds).
    tile_owner: Option<(u64, ContentSpace)>,
    /// The resident tiles' bitmaps, keyed like the LRU beside them. A
    /// HashMap (was a `Vec` of pairs, #90): lookup/evict/clear are O(1)
    /// hash operations instead of O(n) `find`/`retain` scans — a forced
    /// `-tile` diagnostic frame enumerates ~33,750 quads, where the scans
    /// costed ~2×10⁸ comparisons per frame (#82 AI1 P3-5/AI3 in-record).
    tiles: std::collections::HashMap<crate::tile::TileKey, ID2D1Bitmap>,
    /// The tile LRU's policy state (bytes, recency; the objects live in
    /// `tiles`) — the same pure [`crate::tile::Lru`] the plan math uses.
    tile_lru: crate::tile::Lru<crate::tile::TileKey>,
    /// The GPU-resident cap derived from `QueryVideoMemoryInfo` at build
    /// ([`crate::tile::budget_cap`]).
    cap_bytes: u64,
    /// `-tile <edge>` (diagnostic): force the tiled path with this grid
    /// edge, bypassing the single-bitmap shortcut — the smoke's
    /// tiled-vs-untiled comparison channel.
    forced_edge: Option<i32>,
    /// The frame's prepared draw list (built by [`GpuStack::prepare`],
    /// consumed by the scene pass) and the levels the stats line reports.
    scene: Scene,
    /// Consecutive `prepare` failures (the [`prepare_escalates`] gate,
    /// #90): cleared on every successful prepare, counted in the paint's
    /// `Err` arm — at [`PREPARE_ESCALATION_FAILURES`] the paint feeds
    /// `DeviceLost` into the failure ladder instead of blanking forever.
    /// Not on the window state on purpose: each ladder rebuild drops the
    /// stack, so the count restarts per stack while the LADDER's own
    /// 3-in-10s window (on the window state) governs the runaway case.
    prepare_failures: u32,
    /// The display segment's application state (#130): the effective
    /// intent (table + session latch, synced per paint by the window),
    /// the lazily built effect graph, and this frame's failure record.
    /// Session-latch state does NOT live here — the latch must survive
    /// ladder rebuilds, so it sits on the window state (the same split
    /// as the device-loss timestamps).
    display: DisplaySegment,
    /// The content space of the master the last `prepare` served (#143) —
    /// or, before the first successful prepare, the session content class
    /// the stack was SEEDED with at create (#173). The effect graph's
    /// intermediate format dispatches on it (an F16Srgb master's composite
    /// input is an f16 bitmap, an Srgb master's stays BGRA8), so
    /// `draw_pass` hands it to the lazy builder — for CONTENT frames;
    /// blank (plan-less) draws read the ARM's implied space instead
    /// (external review P1: the stamp may describe a dead frame across a
    /// display clear). A space change mismatches `built_for` and rebuilds
    /// the graph lazily — the same mechanism a viewport resize uses.
    /// Plain Copy data, safe between the COM fields.
    frame_space: ContentSpace,
    /// The OUTPUT FACE this stack was built for (#156, ADR 0004 D3): the
    /// swapchain format and color-space declaration follow it
    /// ([`face_format`]). The window wiring reconciles it against
    /// `transform_stage::clamped_surface` between paints — a wide↔narrow
    /// content flip on an AC machine swaps the whole stack (the P-C-proven
    /// `create` path; ResizeBuffers format changes were never probed and
    /// stay unexplored). Plain Copy data, safe between the COM fields.
    pub(crate) face: OutputSurface,
    /// The byte ledger (ticket's 分类记账) — observable at close.
    pub(crate) ledger: crate::tile::MemLedger,
    /// Opt-in `RIVIV_HDR_DIAG` sequence counter and last readback signature
    /// (zero-cost plain integers when `RIVIV_HDR_DIAG` is unset).
    diag_seq: u32,
    diag_last_sig: Option<(OutputSurface, DisplayArm, u16, u32, u32, bool)>,
    // NOTE: the device-loss timestamps do NOT live on the stack — the
    // ladder rebuilds the stack on every loss, and history dying with it
    // would make the 3-in-10s escalation unreachable. They sit on the
    // window state (`gpu_failures`), surviving rebuilds (design §7).
}

/// The frame's prepared draw list: what the scene pass draws after `Clear`.
#[derive(Debug, Default)]
enum Scene {
    /// Nothing (a degenerate frame): the clear IS the frame.
    #[default]
    Clear,
    /// One bitmap of `level` over the whole scene rect (level 0 = the plain
    /// #80/#81 path, level ≥ 1 = a giant's prefiltered overview).
    Base { level: u32, w: u32, h: u32 },
    /// The giant path: haloed tiles, each clipped to its logical interior.
    Tiles {
        level: u32,
        quads: Vec<crate::tile::TileRequest>,
    },
}

/// The driver's video-memory budget for this process — DXGI's
/// `QueryVideoMemoryInfo` on the LOCAL segment, which is what the driver
/// reserves for us specifically (not the adapter's total VRAM). `None`
/// when the adapter is not an `IDXGIAdapter3` (pre-1709 or a wrapper) or
/// the query fails: the caller then runs on [`crate::tile::SELF_CAP_BYTES`].
/// A missing budget costs a conservative cap, never a renderer.
fn video_memory_budget(dxgi_device: &IDXGIDevice) -> Option<u64> {
    // SAFETY: read-only parent query on the live adapter.
    let adapter = unsafe { dxgi_device.GetAdapter() }.ok()?;
    let adapter3: IDXGIAdapter3 = adapter.cast().ok()?;
    let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    // SAFETY: node 0 always exists on an adapter D3D11 handed us; the out
    // struct is a valid local.
    unsafe { adapter3.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info) }.ok()?;
    Some(info.Budget)
}

/// The bitmap properties behind every surface this stack creates:
/// `format` follows the surface's role (the swapchain target and its
/// siblings via [`face_format`], the f16 upload/intermediate arm via
/// [`upload_format`]), alpha is always IGNORE — the #137 probe proved
/// `R16G16B16A16_FLOAT` + IGNORE CreateBitmaps and draws — and alpha 1
/// everywhere in the composite makes the IGNORE semantics byte-exact on
/// the UNORM side either way. DPI 96 keeps the metadata honest (unit
/// mode PIXELS ignores it for math); `options` varies per call site.
fn bitmap_properties_for(
    format: DXGI_FORMAT,
    options: D2D1_BITMAP_OPTIONS,
) -> D2D1_BITMAP_PROPERTIES1 {
    D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format,
            alphaMode: D2D1_ALPHA_MODE_IGNORE,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: options,
        colorContext: ManuallyDrop::new(None),
    }
}

/// Build the whole stack (design §3's chain, in order) on the FACE the
/// caller decided (#156): `Legacy` is the pre-#156 stack byte-for-byte,
/// `AcScRgb` the AC declaration's FP16 face (ADR 0004 D3 — `R16G16B16A16_FLOAT`
/// swapchain, `SetColorSpace1(scRGB)` via a `SwapChain3` QI; both steps
/// FAIL LOUD here so the caller's D6 ratchet latches the arm off before
/// any draw — a half-declared AC face would be fake color territory).
/// Returns the stack plus the EFFECTIVE renderer kind (auto resolves to
/// hardware or WARP by what actually created) — the caller stores it for
/// same-kind runtime rebuilds. Errors are environment diagnoses
/// (strings): since #90 there is no renderer below this one — the
/// startup caller fatals with the diagnosis (ADR 0001 system-level;
/// `auto` has already tried hardware AND WARP by the time the error
/// surfaces), and a mid-session rebuild failure lands in the same
/// deferred fatal.
///
/// `content` seeds [`GpuStack::frame_space`] with the SESSION's content
/// class (#173): between creation and the first successful prepare the
/// stamp does not exist yet, but a blank draw (a failed prepare's
/// `present_clear`) already answers the synced arm — without the seed
/// the default `Srgb` meets a wide arm as a bogus "wiring bug" refusal
/// and reroutes prepare failures into the display ratchets. The seed is
/// the same input the arm derivation reads, so seed-vs-arm mismatch is
/// structurally impossible and the stamp stays the truth from the first
/// prepare on.
pub(crate) fn create(
    view: HWND,
    top: HWND,
    request: RendererKind,
    face: OutputSurface,
    content: ContentSpace,
) -> Result<(GpuStack, RendererKind), String> {
    // 1. The D3D device. The request picks the driver ladder: `warp` and
    //    `d2d` are single-driver diagnostics (a failing `d2d` request fails
    //    outright — it never swaps in WARP, design §2); `auto` retries on
    //    WARP.
    let (d3d_device, effective) = match request {
        RendererKind::Warp => (create_d3d_device(true)?, RendererKind::Warp),
        RendererKind::D2d => (create_d3d_device(false)?, RendererKind::D2d),
        _ => match create_d3d_device(false) {
            Ok(device) => (device, RendererKind::D2d),
            Err(hw_error) => {
                let device = create_d3d_device(true)
                    .map_err(|warp_error| format!("hardware: {hw_error}; warp: {warp_error}"))?;
                (device, RendererKind::Warp)
            }
        },
    };
    // 2. DXGI device → D2D factory → D2D device → device context (design
    //    §3-2). SINGLE_THREADED: every object here lives on the UI thread
    //    only (ADR 0002 D8).
    // (cast is a safe QI in windows-core 0.62 — no unsafe, no label.)
    let dxgi_device: IDXGIDevice = d3d_device
        .cast()
        .map_err(|e| format!("cast to IDXGIDevice failed: {e}"))?;
    // The generic D2D1CreateFactory QIs the requested interface — ask for
    // Factory1 directly (CreateDevice lives there, not on the base
    // factory).
    // SAFETY: process-wide factory creation taking only the enum + options
    // None; the result is checked.
    let factory: ID2D1Factory1 =
        unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
            .map_err(|e| format!("D2D1CreateFactory failed: {e}"))?;
    // SAFETY: both operands are live; the result is checked.
    let d2d_device = unsafe { factory.CreateDevice(&dxgi_device) }
        .map_err(|e| format!("D2D factory CreateDevice failed: {e}"))?;
    // SAFETY: the device is live; the options enum is a plain value.
    let context: ID2D1DeviceContext =
        unsafe { d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE) }
            .map_err(|e| format!("CreateDeviceContext failed: {e}"))?;
    // 3. The flip swapchain on the viewport child (design §3-3): two
    //    buffers, FLIP_DISCARD, no scaling — the D4 posture. Width/height 0
    //    take the target window's current client size.
    // SAFETY: read-only adapter query on the live device.
    let adapter =
        unsafe { dxgi_device.GetAdapter() }.map_err(|e| format!("GetAdapter failed: {e}"))?;
    // SAFETY: read-only parent query on the live adapter.
    let dxgi_factory: IDXGIFactory2 = unsafe { adapter.GetParent() }
        .map_err(|e| format!("GetParent(IDXGIFactory2) failed: {e}"))?;
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: 0,
        Height: 0,
        Format: face_format(face), // dual arms: BGRA8 legacy / FP16 scRGB (ADR 0004 D3)
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        Scaling: DXGI_SCALING_NONE,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: 0,
    };
    // SAFETY: the factory, device and target window are live; `desc`
    // outlives the call; the two None slots (fullscreen desc, restrict-
    // to-output) are the documented windowed form.
    let swapchain =
        unsafe { dxgi_factory.CreateSwapChainForHwnd(&d3d_device, view, &desc, None, None) }
            .map_err(|e| format!("CreateSwapChainForHwnd failed: {e}"))?;
    // The AC face's declaration (ADR 0004 D3, P-C-probed form): the
    // scRGB color-space declaration goes through the SwapChain3 QI —
    // BOTH steps fail loud (the D6 ratchet latches the arm off before
    // any draw; a FP16 buffer the OS reads as sRGB gamma would be fake
    // color). The stack keeps the plain IDXGISwapChain1; the QI'd
    // interface drops after the call.
    if face == OutputSurface::AcScRgb {
        // #172's fault seam: a consumed count refuses the declaration
        // BEFORE the QI — create fails on the AC face, the caller's D6
        // ratchet latches ac_surface_latched at creation and folds the
        // session to the legacy face. Inert unless RIVIV_FAULT armed it.
        if crate::fault::consume_ac_create() {
            return Err("fault-injected AC surface refusal (RIVIV_FAULT seam)".to_string());
        }
        let sc3: IDXGISwapChain3 = swapchain
            .cast()
            .map_err(|e| format!("cast to IDXGISwapChain3 failed: {e}"))?;
        // SAFETY: the QI'd swapchain is live; the color-space enum is a
        // plain value.
        unsafe { sc3.SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709) }
            .map_err(|e| format!("SetColorSpace1(scRGB) failed: {e}"))?;
        drop(sc3);
        // The AC face's one breadcrumb — the smoke's `surface=ac-*`
        // channel. The legacy face prints NOTHING here: narrow sessions'
        // stderr must stay byte-identical.
        eprintln!("riviv: output-surface=ac-scrgb");
    }
    if hdr_diag_level() >= 1 {
        // SAFETY: read-only descriptor/support queries on the live swapchain.
        let sc_desc = unsafe { swapchain.GetDesc1() }.ok();
        let cs_support = swapchain.cast::<IDXGISwapChain3>().ok().and_then(|sc3| {
            // SAFETY: read-only color space support query on the live swapchain.
            unsafe { sc3.CheckColorSpaceSupport(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709) }.ok()
        });
        if let Some(d) = sc_desc {
            eprintln!(
                "riviv-diag: gpu_create face={face:?} eff={effective:?} fmt={} size={}x{} swap_effect={} bufs={} flags={:#x} scrgb_support={}",
                d.Format.0,
                d.Width,
                d.Height,
                d.SwapEffect.0,
                d.BufferCount,
                d.Flags,
                cs_support.map_or_else(|| "n/a".to_string(), |v| format!("{v:#x}")),
            );
        }
    }
    // 4. Alt+Enter would race the viewer's own fullscreen toggle (design
    //    §3-4) — and the association counts per TOP-LEVEL window, hence
    //    `top`, not the child.
    // SAFETY: both windows are live on this thread.
    unsafe { dxgi_factory.MakeWindowAssociation(top, DXGI_MWA_NO_ALT_ENTER) }
        .map_err(|e| format!("MakeWindowAssociation failed: {e}"))?;
    // 5. The target bitmap over the swapchain's buffer 0 (design §3-5),
    //    then the context posture: unit mode PIXELS once (dest coordinates
    //    are physical pixels), ALIASED + COPY for the pixel-exact contract.
    //    SetTransform is NEVER called anywhere in this arm — the identity
    //    audit is a grep, design §4-2. The bitmap format follows the face
    //    (FP16 on the AC arm — the D2D target must match the FP16 buffers
    //    or CreateBitmapFromDxgiSurface refuses).
    // SAFETY: read-only buffer query on the live swapchain.
    let surface: IDXGISurface = unsafe { swapchain.GetBuffer(0) }
        .map_err(|e| format!("swapchain GetBuffer(0) failed: {e}"))?;
    // SAFETY: the surface and context are live; the properties struct is a
    // stack temporary outliving the call.
    let target_bitmap = unsafe {
        context.CreateBitmapFromDxgiSurface(
            &surface,
            Some(&bitmap_properties_for(
                face_format(face),
                D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            )),
        )
    }
    .map_err(|e| format!("CreateBitmapFromDxgiSurface failed: {e}"))?;
    // SetTarget takes the parent ID2D1Image (no auto upcast in 0.62).
    let target: ID2D1Image = target_bitmap
        .cast()
        .map_err(|e| format!("cast target to ID2D1Image failed: {e}"))?;
    drop(target_bitmap); // the Image reference keeps the object alive
    // SAFETY: plain mode setters and the target bind on the live context.
    unsafe {
        context.SetUnitMode(D2D1_UNIT_MODE_PIXELS);
        context.SetAntialiasMode(D2D1_ANTIALIAS_MODE_ALIASED);
        context.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_COPY);
        context.SetTarget(Some(&target));
    }
    // 6. The giant path's bound: runtime query (design §3-6), plus the
    //    video-memory budget the tile LRU's cap derives from (#82).
    // SAFETY: pure size query on the live context.
    let max_bitmap = unsafe { context.GetMaximumBitmapSize() };
    // The clip primitives live on the render-target base (see the struct
    // field's note) — one QI here, none per tile.
    let render_target: ID2D1RenderTarget = context
        .cast()
        .map_err(|e| format!("cast context to ID2D1RenderTarget failed: {e}"))?;
    let budget = video_memory_budget(&dxgi_device);
    let cap_bytes = crate::tile::budget_cap(budget);
    eprintln!(
        "riviv: d2d max_bitmap={max_bitmap} tile cap={cap_bytes} (dxgi budget={})",
        match budget {
            Some(b) => b.to_string(),
            None => "unavailable".to_string(),
        }
    );
    let stack = GpuStack {
        target: Some(target),
        bitmap: None,
        context,
        render_target,
        swapchain,
        d2d_device,
        dxgi_device,
        factory,
        d3d_device,
        backend: backend_label(effective != RendererKind::Warp),
        backend_kind: if effective != RendererKind::Warp {
            Backend::Hardware
        } else {
            Backend::Warp
        },
        max_bitmap,
        uploaded: None,
        tile_owner: None,
        tiles: std::collections::HashMap::new(),
        tile_lru: crate::tile::Lru::new(cap_bytes),
        cap_bytes,
        // The `-tile` diagnostic arrives at paint time (apply_diagnostics),
        // not here: the window state owns it and syncs it per paint.
        forced_edge: None,
        scene: Scene::Clear,
        prepare_failures: 0,
        // The judge's verdict arrives with the first paint's intent sync
        // (#130), not here: the window state owns the decision point.
        display: DisplaySegment::default(),
        // The first paint's prepare stamps the master's own space in
        // before any draw reads it (#143) — but until that first
        // successful prepare the SEED (the session's content class,
        // create's `content`) answers, so a blank draw on a fresh stack
        // can never meet its own arm as a mismatch (#173).
        frame_space: content,
        // The face `create` was called with (#156): the swapchain and the
        // target bitmap were literally built for it.
        face,
        ledger: crate::tile::MemLedger {
            cap: cap_bytes,
            ..crate::tile::MemLedger::default()
        },
        diag_seq: 0,
        diag_last_sig: None,
    };
    Ok((stack, effective))
}

/// The D3D11 device half of the creation chain (design §3-1). BGRA_SUPPORT
/// is mandatory — D2D interop requires it. The debug layer is deliberately
/// NOT requested: the shipped exe carries no SDK debug binaries contract.
fn create_d3d_device(warp: bool) -> Result<ID3D11Device, String> {
    let driver = if warp {
        D3D_DRIVER_TYPE_WARP
    } else {
        D3D_DRIVER_TYPE_HARDWARE
    };
    let name = if warp { "warp" } else { "hardware" };
    let mut device: Option<ID3D11Device> = None;
    // SAFETY: the out-pointer is a valid local; the None adapter + driver
    // enum is the standard creation form; feature levels None = the
    // default 11_0→9_1 ladder; the immediate context is not needed (all
    // drawing routes through D2D).
    unsafe {
        D3D11CreateDevice(
            None,
            driver,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
    }
    .map_err(|e| format!("D3D11CreateDevice({name}) failed: {e}"))?;
    device.ok_or_else(|| format!("D3D11CreateDevice({name}) returned a null device"))
}

impl GpuStack {
    /// (Re)create the base bitmap when the displayed [`UploadKey`] differs
    /// from the resident one — the CPU level's bytes upload in the same
    /// step (one CreateBitmap with source data, no intermediate surface,
    /// design §5). The pitch is the tightly-packed
    /// `width * upload_bpp(key.content_space)` (pixels.rs). Level 0 is
    /// the master; level ≥ 1 is a giant's prefiltered overview.
    ///
    /// The upload format follows the key's content space (#143, ADR 0003
    /// D6 entry 4): an Srgb level uploads its own BGRA bytes into a
    /// `B8G8R8A8_UNORM` bitmap; an F16Srgb level's halves upload into an
    /// `R16G16B16A16_FLOAT` bitmap DIRECTLY — the stored layout (RGBA
    /// half LE, tightly packed, top-down) is byte-identical to the DXGI
    /// format's, so there is no staging buffer and no quantize; the
    /// conversion to 8-bit happens inside the composite (the output
    /// surface stays frozen, ADR 0003 D3). The bytes are the `cpu_source`
    /// class only — nothing here is in-flight anymore.
    fn ensure_base(&mut self, key: UploadKey, pixels: &[u8]) -> Result<(), String> {
        if self.uploaded == Some(key) {
            return Ok(());
        }
        // Drop the old bitmap first: the context holds no other reference
        // and the creation below copies synchronously.
        self.bitmap = None;
        self.uploaded = None;
        let wide = key.wide;
        let high = key.high;
        let bpp = upload_bpp(key.content_space) as usize;
        let pitch = wide
            .checked_mul(bpp as u32)
            .ok_or_else(|| format!("frame {wide}x{high} pitch overflows"))?;
        debug_assert_eq!(
            pixels.len(),
            wide as usize * high as usize * bpp,
            "the level's bytes match its dimensions at the space's own width"
        );
        // SAFETY: `pixels` holds exactly wide*high*bpp readable bytes (the
        // master/level invariant: tightly packed top-down, in the layout
        // `upload_format(key.content_space)` describes) and outlives this
        // synchronous copy; the properties struct is a valid stack
        // temporary.
        let bitmap = unsafe {
            self.context.CreateBitmap(
                D2D_SIZE_U {
                    width: wide,
                    height: high,
                },
                Some(pixels.as_ptr().cast()),
                pitch,
                &bitmap_properties_for(upload_format(key.content_space), D2D1_BITMAP_OPTIONS_NONE),
            )
        }
        .map_err(|e| format!("D2D CreateBitmap({wide}x{high}) failed: {e}"))?;
        // DrawBitmap takes the parent ID2D1Bitmap (no auto upcast in 0.62)
        // — one QI per upload, none per frame.
        let bitmap_base: ID2D1Bitmap = bitmap
            .cast()
            .map_err(|e| format!("cast frame bitmap to ID2D1Bitmap failed: {e}"))?;
        drop(bitmap); // the base-interface reference keeps the object alive
        self.bitmap = Some(bitmap_base);
        self.uploaded = Some(key);
        Ok(())
    }

    /// Copy one tile's haloed source rectangle out of the level's tightly
    /// packed CPU pixels into a tight staging buffer and upload it. The
    /// staging copy is the `in-flight` byte class; it is released before
    /// this returns (its peak is what the ledger keeps). The source rows
    /// follow the tile key's content space (#142: 4 bytes per pixel Srgb,
    /// 8 for the f16 halves) and the staging rows are the SAME layout
    /// (#143): the copy is a same-format memcpy either way — an F16Srgb
    /// tile's half rows upload into an `R16G16B16A16_FLOAT` bitmap
    /// byte-for-byte, no quantize (the composite converts, ADR 0003 D3).
    fn upload_tile(
        &mut self,
        quad: &crate::tile::TileRequest,
        level_pixels: &[u8],
        level_w: u32,
        level_h: u32,
    ) -> Result<ID2D1Bitmap, String> {
        let wide = quad.src.w as u32;
        let high = quad.src.h as u32;
        if wide == 0 || high == 0 {
            return Err("a zero-area tile has no bitmap".into());
        }
        let bpp = upload_bpp(quad.key.content_space) as usize;
        let row_bytes = wide as usize * bpp;
        let pitch = level_w as usize * bpp;
        if quad.src.right() as u32 > level_w || quad.src.bottom() as u32 > level_h {
            return Err(format!(
                "tile source {:?} escapes the {level_w}x{level_h} level",
                quad.src
            ));
        }
        let mut staging = vec![0u8; row_bytes * high as usize];
        for row in 0..high as usize {
            let src_off = (quad.src.y as usize + row) * pitch + quad.src.x as usize * bpp;
            let dst_off = row * row_bytes;
            let Some(src_row) = level_pixels.get(src_off..src_off + row_bytes) else {
                return Err(format!("tile source row {row} is outside the level buffer"));
            };
            staging[dst_off..dst_off + row_bytes].copy_from_slice(src_row);
        }
        self.ledger.note_inflight(staging.len() as u64);
        // SAFETY: `staging` holds exactly wide*high*bpp readable bytes (filled
        // row by row above) and outlives this synchronous copy; the
        // properties struct is a valid stack temporary.
        let bitmap = match unsafe {
            self.context.CreateBitmap(
                D2D_SIZE_U {
                    width: wide,
                    height: high,
                },
                Some(staging.as_ptr().cast()),
                row_bytes as u32,
                &bitmap_properties_for(
                    upload_format(quad.key.content_space),
                    D2D1_BITMAP_OPTIONS_NONE,
                ),
            )
        } {
            Ok(bitmap) => bitmap,
            Err(e) => {
                // The staging buffer dies with this call either way; the
                // ledger must not keep counting it (external review AI1
                // P2-4: a failed creation used to leave `inflight` stuck at
                // the staging size for the rest of the session).
                self.ledger.note_inflight(0);
                return Err(format!("D2D tile CreateBitmap({wide}x{high}) failed: {e}"));
            }
        };
        // Dropped here, not at the end of the function: the staging buffer
        // is dead the moment the (synchronous) copy returned.
        drop(staging);
        self.ledger.note_inflight(0);
        let bitmap_base: ID2D1Bitmap = bitmap
            .cast()
            .map_err(|e| format!("cast tile bitmap to ID2D1Bitmap failed: {e}"))?;
        drop(bitmap);
        Ok(bitmap_base)
    }

    /// Build this frame's draw list: pick the level/form ([`tile::plan_frame`]),
    /// upload whatever is missing (the base bitmap, or the tiles that are
    /// not resident), and record the ledger. Runs BEFORE BeginDraw: every
    /// device-side allocation happens here, so the scene pass itself is
    /// only draw commands.
    ///
    /// `content_space` is the master's own mark (#141, ADR 0003 D1) — the
    /// key term every layer below (LevelCache, upload key, tiles) carries
    /// alongside `frame_gen`; the caller reads it off the same master it
    /// hands the [`LevelSource`], so the two can never disagree.
    ///
    /// `forced_edge` is the `-tile` diagnostic, synced from the window
    /// state per paint — so it also reaches a stack built before the
    /// switch was applied (a single-instance handoff), and `None`/0 always
    /// means the natural level/tile decision.
    pub(crate) fn prepare(
        &mut self,
        frame_gen: u64,
        master: (u32, u32),
        content_space: ContentSpace,
        plan: &DrawPlan,
        diag: Diagnostics,
        src: &mut dyn LevelSource,
    ) -> Result<(), String> {
        self.forced_edge = diag.tile_edge.filter(|edge| *edge > 0);
        // Reset first, assign on success: an Err exit below (a refused
        // level, a failed base upload) must not leave the PREVIOUS frame's
        // scene in the close-time stats line (external review AI3 P3).
        self.scene = Scene::Clear;
        // A new frame generation invalidates every tile and every cached
        // CPU level (their pixels can never be drawn again); a content-
        // space change does the same (#141) — a different space's bytes
        // are a different master's.
        src.rebind(frame_gen, content_space);
        // Stamp the master's space for the draw pass (#143): the effect
        // graph's intermediate format follows it, so a space change (like
        // a size change) rebuilds the graph lazily at the next draw.
        self.frame_space = content_space;
        if self.tile_owner != Some((frame_gen, content_space)) {
            for key in self.tile_lru.clear() {
                self.tiles.remove(&key);
            }
            self.tile_owner = Some((frame_gen, content_space));
        }
        // #172's fault seam, placed at the HEAD of the fallible region —
        // deliberately AFTER the stamp above (external review P2): a real
        // prepare failure (a refused level, a failed upload) always
        // happens with the stamp already written, so the synthetic one
        // must too — an entry-point injection on a stack whose stamp is
        // stale (an arm flip without a face rebuild) would feed the
        // mismatch table a bogus "wiring bug" refusal. With the stamp
        // done, a consumed count refuses the upload exactly like a real
        // one: the paint blanks the frame and the consecutive-failure
        // counter feeds the prepare escalation. Inert unless RIVIV_FAULT
        // armed it.
        if crate::fault::consume_prepare() {
            return Err("fault-injected upload failure (RIVIV_FAULT seam)".to_string());
        }
        let dest = crate::tile::Rect::new(plan.dx, plan.dy, plan.rw, plan.rh);
        let viewport = crate::tile::Rect::new(0, 0, plan.cw, plan.ch);
        let frame_plan = {
            crate::tile::plan_frame(
                frame_gen,
                content_space,
                crate::tile::FrameGeometry {
                    master: (master.0 as i32, master.1 as i32),
                    render: (plan.rw, plan.rh),
                    dest,
                    viewport,
                },
                self.max_bitmap,
                self.cap_bytes,
                // The CPU level budget: the level bitmap is materialized
                // before upload, so a level the cache would refuse must
                // deepen here instead of blanking the frame later.
                crate::mip::LEVEL_CACHE_BYTES,
                self.forced_edge, // synced from the window state per paint
            )
        };
        match frame_plan {
            crate::tile::FramePlan::Blank => {
                // A stale base bitmap must not stay device-resident behind a
                // frame that does not draw it (the ledger reports tiles only).
                self.bitmap = None;
                self.uploaded = None;
                self.scene = Scene::Clear;
            }
            crate::tile::FramePlan::Base { level } => {
                let (wide, high, pixels) = src
                    .level(level)
                    .ok_or_else(|| format!("level {level} source is unavailable"))?;
                let key = UploadKey::new(frame_gen, content_space, level, wide, high);
                self.ensure_base(key, pixels)?;
                // The overview bitmap counts against the same cap the tile
                // LRU fills: a giant panned at 1:1 (LRU near cap) then
                // zoomed out to fit would otherwise report — and hold —
                // cap + overview. Trim the LRU to the remaining headroom
                // so `gpu <= cap` holds on this transition too (external
                // review AI3 P2-2; the S5c sweep asserts the strict bound).
                // The charge follows the content space (#143): an F16Srgb
                // overview is an 8-byte-per-pixel f16 bitmap.
                let base =
                    crate::tile::resident_bytes(content_space, i64::from(wide) * i64::from(high));
                if level > 0 {
                    for key in self.tile_lru.trim_to(self.cap_bytes.saturating_sub(base)) {
                        self.tiles.remove(&key);
                        self.ledger.tile_evictions += 1;
                    }
                }
                self.scene = Scene::Base {
                    level,
                    w: wide,
                    h: high,
                };
            }
            crate::tile::FramePlan::Tiles { level, tiles } => {
                // Same for the tiled form: the tiles ARE the source here, and a
                // level bitmap left from an earlier zoom would inflate real VRAM
                // without showing up in `gpu_resident`.
                self.bitmap = None;
                self.uploaded = None;
                let (level_w, level_h, pixels) = src
                    .level(level)
                    .ok_or_else(|| format!("level {level} tile source is unavailable"))?;
                let mut last_error: Option<String> = None;
                // Pass 1: mark every already-resident tile of THIS frame hot
                // before any insert can evict — an insert then only reclaims
                // NON-frame (cold) entries. Without this, panning towards
                // decreasing tile indices could insert new tiles whose
                // eviction of the not-yet-touched still-visible ones left
                // letterbox holes mid-image (external review AI1 P2-1: the
                // plan's `frame_bytes <= cap` guarantee is only sound with
                // this recency fixup; the forced `-tile` diagnostic bypasses
                // the guarantee and may partially cover by design).
                for quad in &tiles {
                    self.tile_lru.touch(&quad.key);
                }
                // Pass 2: upload what is missing.
                for quad in &tiles {
                    if self.tile_lru.touch(&quad.key) {
                        continue;
                    }
                    match self.upload_tile(quad, pixels, level_w, level_h) {
                        Ok(bitmap) => {
                            let bytes = quad.bytes();
                            for key in self.tile_lru.insert(quad.key, bytes) {
                                self.tiles.remove(&key);
                                self.ledger.tile_evictions += 1;
                            }
                            if self.tile_lru.contains(&quad.key) {
                                self.tiles.insert(quad.key, bitmap);
                                self.ledger.tile_uploads += 1;
                            } else {
                                // Refused: a single tile larger than the
                                // whole cap. Its column shows the cleared
                                // background this frame (the fallback the
                                // ticket's ladder is meant to keep rare) —
                                // the post-pass verification below counts it.
                            }
                        }
                        Err(e) => {
                            // The per-tile detail goes to the summary line
                            // below: a persistent failure would otherwise print
                            // once per tile per paint (animations included).
                            last_error = Some(e);
                        }
                    }
                }
                // Post-pass verification (external review AI2, P2-1 side-note):
                // a tile uploaded EARLIER in this frame can still have been
                // evicted by a later insert on the forced-diagnostic path —
                // count those too, so the evidence line does not underreport
                // the holes the draw will actually show.
                let resident_now = tiles
                    .iter()
                    .filter(|q| self.tiles.contains_key(&q.key))
                    .count();
                // The post-pass count is the ground truth: it covers upload
                // failures, refusals, AND same-frame evictions uniformly
                // (external review AI3 P3: the per-tile increments used to
                // double-count with it).
                let missing = tiles.len() - resident_now;
                if missing > 0 {
                    eprintln!(
                        "riviv: {missing} of {} tiles are not resident this frame{}",
                        tiles.len(),
                        match &last_error {
                            Some(e) => format!(" (last error: {e})"),
                            None => String::new(),
                        }
                    );
                }
                self.scene = Scene::Tiles {
                    level,
                    quads: tiles,
                };
            }
        }
        self.ledger.cpu_source = src.cpu_bytes();
        self.ledger.mip_builds = src.level_builds();
        // The base class counts the CURRENT plan's level bitmap: a tiled
        // frame holds no base (the tiles ARE the source), while an overview
        // frame's cost is exactly that bitmap — reading `uploaded` instead
        // would report a stale level from an earlier frame of the session.
        // The cost follows the plan's content space (#143): 4 bytes per
        // pixel Srgb, 8 for the f16 arm.
        self.ledger.gpu_base = match &self.scene {
            Scene::Base { level, w, h } if *level > 0 => {
                crate::tile::resident_bytes(content_space, i64::from(*w) * i64::from(*h))
            }
            _ => 0,
        };
        self.ledger
            .note_gpu(self.ledger.gpu_base + self.tile_lru.total_bytes());
        self.ledger.cap = self.cap_bytes;
        // A successful prepare clears the consecutive-failure count (the
        // escalation counts FAILURES IN A ROW — one good frame restarts
        // it; see [`prepare_escalates`]).
        self.prepare_failures = 0;
        Ok(())
    }

    /// The display-segment intent sync (#130, #156's shape): the arm the
    /// window side computed ([`DisplayArm`] — the table's answer run
    /// through the session ratchets and the live face's clamp) and the
    /// profile the effect's destination context loads (`None` where the
    /// arm needs no file). Called per paint and before every dump — one
    /// channel for arm flips, latch flips, and profile changes, each of
    /// which just changes the intent and lets the lazy graph builder
    /// react.
    pub(crate) fn sync_display_intent(
        &mut self,
        arm: DisplayArm,
        profile: Option<&std::path::Path>,
        hdr_white_mscale: u16,
    ) {
        let profile = profile.map(|p| p.to_path_buf());
        if self
            .display
            .intent
            .as_ref()
            .is_some_and(|(a, p, ws)| *a == arm && *p == profile && *ws == hdr_white_mscale)
        {
            return; // unchanged intent: the graph (if any) stays valid
        }
        self.display.intent = Some((arm, profile, hdr_white_mscale));
        // The graph is intent-shaped (its destination context, HDR white
        // scale, and input wiring belong to one intent): drop & rebuild lazily.
        self.display.graph = None;
    }

    /// Drains this frame's effect failure as its (class, detail) pair —
    /// the D6 ratchets' feed (construction or effect draw, whichever
    /// happened last; the window state counts consecutive failures per
    /// class and latches at `transform_stage::STAGE_DEGRADE_FAILURES`,
    /// the AC face immediately). None on every clean frame.
    pub(crate) fn take_display_failure(&mut self) -> Option<(DisplayFailureClass, String)> {
        self.display.failure.take()
    }

    /// The LIVE user effect chain (#185, ADR 0006 D9): the toggle's shown
    /// state and the output fingerprint's chain term read THIS, never the
    /// config key — a build failure drops the chain for the session here
    /// (`ensure_effect_graph`'s Err arm), and every consumer must see the
    /// drop or the display lies about what is running.
    pub(crate) fn effect_chain(&self) -> EffectChain {
        self.display.chain
    }

    /// Set the chain (the toggle, the Options OK, and every stack
    /// (re)installation's seed): an unchanged chain is a no-op; a change
    /// re-keys the graph exactly like an intent flip (`built_for` carries
    /// the chain — the lazy builder rebuilds on the next paint).
    pub(crate) fn set_effect_chain(&mut self, chain: EffectChain) {
        if self.display.chain != chain {
            self.display.chain = chain;
            self.display.graph = None;
        }
    }

    /// The failure class the CURRENT intent arm feeds (the drain routes
    /// by it): the AC arm's failures latch the face, the legacy-wide
    /// arms' re-derive, the narrow arm's degrade the sRGB segment.
    fn failure_class(&self) -> DisplayFailureClass {
        match self.display.intent.as_ref().map(|(arm, _, _)| *arm) {
            Some(DisplayArm::P3ToScRgb | DisplayArm::ScRgbDirect) => DisplayFailureClass::AcFace,
            Some(DisplayArm::P3ToSrgb | DisplayArm::P3ToDisplay) => DisplayFailureClass::WideLegacy,
            _ => DisplayFailureClass::Narrow,
        }
    }

    /// Query the DXGI HDR output descriptor (`IDXGIOutput6::GetDesc1`)
    /// matching `monitor` by walking the live `IDXGIFactory1` parent of
    /// `self.dxgi_device` (zero static `dxgi.dll` import — pure COM
    /// vtable calls over the existing D3D11-created DXGI device, also
    /// finding outputs attached to secondary adapters on hybrid GPU
    /// systems). Returns `None` if no matching `IDXGIOutput6` exists.
    pub(crate) fn query_monitor_hdr_output(
        &self,
        monitor: HMONITOR,
    ) -> Option<crate::display_profile::DxgiHdrOutput> {
        // SAFETY: read-only parent queries on the live DXGI device and
        // its owning factory; bounded loops terminate on DXGI_ERROR_NOT_FOUND.
        let adapter = unsafe { self.dxgi_device.GetAdapter() }.ok()?;
        // SAFETY: read-only COM parent query for IDXGIFactory1.
        let mut factory: IDXGIFactory1 = unsafe { adapter.GetParent() }.ok()?;
        // DXGI caches output descriptors (including dynamic laptop
        // `MaxLuminance`) on `IDXGIFactory1` until a fresh factory is created
        // after `IsCurrent()` returns FALSE (MSDN DXGI HDR best practice).
        // SAFETY: read-only currency check on the live DXGI factory.
        if !unsafe { factory.IsCurrent() }.as_bool()
            && let Some(fresh) = create_fresh_dxgi_factory1()
        {
            if hdr_diag_level() >= 1 {
                eprintln!("riviv-diag: dxgi_factory refreshed (IsCurrent=false)");
            }
            factory = fresh;
        }
        for a_idx in 0..32u32 {
            // SAFETY: read-only adapter enumeration on the live factory.
            let Ok(enum_adapter) = (unsafe { factory.EnumAdapters1(a_idx) }) else {
                break;
            };
            for o_idx in 0..32u32 {
                // SAFETY: read-only output enumeration on the live adapter.
                let Ok(output) = (unsafe { enum_adapter.EnumOutputs(o_idx) }) else {
                    break;
                };
                let Ok(output6) = output.cast::<IDXGIOutput6>() else {
                    continue;
                };
                // SAFETY: read-only descriptor query on the live IDXGIOutput6.
                let Ok(desc) = (unsafe { output6.GetDesc1() }) else {
                    continue;
                };
                if hdr_diag_level() >= 1 {
                    eprintln!(
                        "riviv-diag: dxgi_out a={a_idx} o={o_idx} match={} cs={} bpc={} min={:.3} max={:.3} max_full={:.3}",
                        desc.Monitor == monitor,
                        desc.ColorSpace.0,
                        desc.BitsPerColor,
                        desc.MinLuminance,
                        desc.MaxLuminance,
                        desc.MaxFullFrameLuminance,
                    );
                }
                if desc.Monitor == monitor {
                    let peak_f = if desc.MaxLuminance > 0.0 && desc.MaxLuminance.is_finite() {
                        desc.MaxLuminance
                    } else if desc.MaxFullFrameLuminance > 0.0
                        && desc.MaxFullFrameLuminance.is_finite()
                    {
                        desc.MaxFullFrameLuminance
                    } else {
                        0.0
                    };
                    return Some(crate::display_profile::DxgiHdrOutput {
                        is_hdr_colorspace: desc.ColorSpace
                            == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
                        max_luminance_nits: peak_f.round().clamp(0.0, f32::from(u16::MAX)) as u16,
                    });
                }
            }
        }
        None
    }

    /// True when the effect graph is usable this frame, building it
    /// lazily when the intent wants one. A construction failure records
    /// the ratchet feed ONCE with the arm's own failure class
    /// (get_or_insert) and answers false; the CALLER decides what a
    /// false means — the narrow arm still draws direct (content visible
    /// untransformed beats blank; the ratchet still counts it), the wide
    /// arms never draw direct and report the no-present failure instead
    /// (#156: a wide graph failure is blank or correct effect, never a
    /// fake-color passthrough). `space` is the prepared master's content
    /// space ([`GpuStack::frame_space`], #143): the intermediate's format
    /// follows it, so a space change rebuilds exactly like a resize.
    fn ensure_effect_graph(&mut self, w: u32, h: u32, space: ContentSpace) -> bool {
        if w == 0 || h == 0 {
            return false;
        }
        let arm = self.current_arm();
        let effective_chain = if arm == DisplayArm::ScRgbDirect {
            EffectChain::default()
        } else {
            self.display.chain
        };
        let hdr_white_mscale = self.current_hdr_white_mscale();
        if let Some(graph) = self.display.graph.as_ref()
            && graph.built_for == (w, h, space, arm, effective_chain, hdr_white_mscale)
        {
            return true;
        }
        self.display.graph = None;
        match self.build_effect_graph(w, h, space, effective_chain) {
            Ok(graph) => {
                self.display.graph = Some(graph);
                true
            }
            Err(e) => {
                let class = self.failure_class();
                // #184 Codex P1: a chain that will not build must be
                // dropped for the session HERE. Never drop the user's SDR
                // chain if `ScRgbDirect` failed (it never uses the chain).
                if arm != DisplayArm::ScRgbDirect && !self.display.chain.is_empty() {
                    eprintln!(
                        "riviv: user effect chain dropped for the session (build failed: {e})"
                    );
                    self.display.chain = EffectChain::default();
                }
                self.display
                    .failure
                    .get_or_insert_with(|| (class, format!("display effect build failed: {e}")));
                false
            }
        }
    }

    /// The current intent's arm (`Direct` when the window side has not
    /// synced yet — the pre-#156 default). Copy read, no borrow held.
    fn current_arm(&self) -> DisplayArm {
        self.display
            .intent
            .as_ref()
            .map_or(DisplayArm::Direct, |(arm, _, _)| *arm)
    }

    fn current_hdr_white_mscale(&self) -> u16 {
        self.display.intent.as_ref().map_or(0, |(_, _, ws)| *ws)
    }

    /// The graph build (#130's applied-artifact list, #156's wide arms):
    /// the viewport-sized intermediate (its format follows the master's
    /// content space — #143, ADR 0003 D4's precision half; `F16P3` shares
    /// the f16 layout, ADR 0004 D2), the ColorManagement effect, and the
    /// intermediate as the effect's input 0. The COLOR CONTEXTS follow
    /// the arm (`self.display.intent`, the same sync `ensure` read):
    ///
    /// - source: the narrow masters' simple sRGB context (the pre-#156
    ///   form, byte-for-byte); an `F16P3` master's CUSTOM context loaded
    ///   from the SAME bytes Stage 1 used as its destination (the P-B
    ///   probe's `CreateColorContext(CUSTOM, mem)` form) — the container
    ///   and the display segment's source can never drift apart.
    /// - destination: the judged display profile FILE for the display
    ///   legs, the simple sRGB context for the pass-through, the simple
    ///   scRGB context for the AC arm (P-B-probed).
    ///
    /// A (space, arm) mismatch is a WIRING BUG: rejected in debug via
    /// the assert and in release via an explicit Err (never a silently
    /// mis-colored graph). The two reachable NON-bug shapes are closed
    /// at the CALLERS, not here: #173 seeds frame_space with the
    /// session's content class at create (a blank on a fresh,
    /// never-prepared stack), and the external-review follow-up makes
    /// plan-less draws feed the ARM'S OWN implied space (a blank after
    /// clear_display_state would otherwise carry a dead frame's stamp) —
    /// with both, every remaining mismatch really is a wiring bug again.
    /// Property writes as before (pointer values /
    /// enum values; both intents RELATIVE_COLORIMETRIC; PREMULTIPLIED;
    /// BEST). Everything here is device-object creation — device losses
    /// do not happen at construction; every error is a context/profile
    /// refusal the ratchets are for.
    /// Build one linear `CLSID_D2D1ColorMatrix` scaling RGB by `scale` while
    /// leaving alpha strictly unscaled (`CLAMP_OUTPUT = FALSE`, `PREMULTIPLIED`).
    /// Shared by `DisplayArm::ScRgbDirect` (HDR gain-map output) and
    /// `DisplayArm::P3ToScRgb` (when Windows HDR mode is active, so SDR/WCG P3
    /// images match the OS SDR reference white instead of rendering at 80 nit).
    fn create_hdr_white_scale_effect(
        &self,
        input: &ID2D1Image,
        scale: f32,
    ) -> Result<(ID2D1Effect, ID2D1Image), String> {
        const D2D1_COLORMATRIX_PROP_COLOR_MATRIX: u32 = 0;
        const D2D1_COLORMATRIX_PROP_ALPHA_MODE: u32 = 1;
        const D2D1_COLORMATRIX_PROP_CLAMP_OUTPUT: u32 = 2;
        const D2D1_COLORMATRIX_ALPHA_MODE_PREMULTIPLIED: u32 = 1;
        // SAFETY: live D2D context; static CLSID.
        let cm = unsafe { self.context.CreateEffect(&CLSID_D2D1ColorMatrix) }
            .map_err(|e| format!("CreateEffect(ColorMatrix) failed: {e}"))?;
        let matrix = hdr_white_scale_matrix_5x4(scale);
        let mut matrix_bytes = [0u8; 80];
        for (slot, val) in matrix_bytes.as_chunks_mut::<4>().0.iter_mut().zip(matrix) {
            *slot = val.to_ne_bytes();
        }
        // SAFETY: property setters on the live ColorMatrix effect; each slice
        // width matches its declared D2D1_PROPERTY_TYPE (80 B for MATRIX_5X4,
        // 4 B for ENUM/BOOL); the caller keeps `input` and `cm` alive in the
        // returned `EffectGraph`.
        unsafe {
            cm.SetValue(
                D2D1_COLORMATRIX_PROP_COLOR_MATRIX,
                D2D1_PROPERTY_TYPE_MATRIX_5X4,
                &matrix_bytes,
            )
            .map_err(|e| format!("SetValue(ColorMatrix) failed: {e}"))?;
            cm.SetValue(
                D2D1_COLORMATRIX_PROP_ALPHA_MODE,
                D2D1_PROPERTY_TYPE_ENUM,
                &D2D1_COLORMATRIX_ALPHA_MODE_PREMULTIPLIED.to_ne_bytes(),
            )
            .map_err(|e| format!("SetValue(ColorMatrix AlphaMode) failed: {e}"))?;
            cm.SetValue(
                D2D1_COLORMATRIX_PROP_CLAMP_OUTPUT,
                D2D1_PROPERTY_TYPE_BOOL,
                &0u32.to_ne_bytes(),
            )
            .map_err(|e| format!("SetValue(ColorMatrix ClampOutput) failed: {e}"))?;
            cm.SetInput(0, Some(input), false);
        }
        let effect_image: ID2D1Image = cm
            .cast()
            .map_err(|e| format!("cast ColorMatrix effect to ID2D1Image failed: {e}"))?;
        Ok((cm, effect_image))
    }

    fn build_effect_graph(
        &self,
        w: u32,
        h: u32,
        space: ContentSpace,
        chain: EffectChain,
    ) -> Result<EffectGraph, String> {
        let (arm, profile, hdr_white_mscale) = match self.display.intent.as_ref() {
            Some((arm, path, ws)) => (*arm, path.as_deref(), *ws),
            None => (DisplayArm::Direct, None, 0),
        };
        // The (space, arm) gate: which graph FORMS this build serves — the
        // color arms (any chain) take the ColorManagement form, a Direct
        // arm with a non-empty chain takes the CM-less form (#183), and
        // `ScRgbDirect` takes the pure-linear HDR SDR-white-level scale
        // (`CLSID_D2D1ColorMatrix`, `CLAMP_OUTPUT = FALSE`, alpha unscaled).
        let chained = !chain.is_empty();
        match (space, arm) {
            (
                ContentSpace::F16P3,
                DisplayArm::P3ToSrgb | DisplayArm::P3ToDisplay | DisplayArm::P3ToScRgb,
            ) => {}
            (ContentSpace::F16ScRgbHdr, DisplayArm::ScRgbDirect) => {}
            (ContentSpace::Srgb | ContentSpace::F16Srgb, DisplayArm::SrgbToDisplay) => {}
            (ContentSpace::Srgb | ContentSpace::F16Srgb, DisplayArm::Direct) if chained => {}
            _ => {
                debug_assert!(
                    false,
                    "effect graph arm {arm:?} does not match the master space {space:?}"
                );
                return Err(format!(
                    "effect graph arm {arm:?} does not match the master space {space:?} — \
                     display intent wiring bug"
                ));
            }
        }
        // SAFETY: the context is live; no source data (a bare TARGET
        // bitmap); the properties struct is a stack temporary outliving
        // the call.
        let intermediate = unsafe {
            self.context.CreateBitmap(
                D2D_SIZE_U {
                    width: w,
                    height: h,
                },
                None,
                0,
                &bitmap_properties_for(upload_format(space), D2D1_BITMAP_OPTIONS_TARGET),
            )
        }
        .map_err(|e| format!("intermediate CreateBitmap failed: {e}"))?;
        // SetTarget/DrawImage/SetInput take the parent ID2D1Image (no
        // auto upcast in 0.62) — one QI per build, none per frame.
        let intermediate_img: ID2D1Image = intermediate
            .cast()
            .map_err(|e| format!("cast intermediate to ID2D1Image failed: {e}"))?;
        drop(intermediate); // the Image reference keeps the object alive

        // HDR scRGB direct presentation arm (ADR 0011): multiply linear
        // relative-to-SDR-white RGB once by `sdr_white_nits / 80.0` via
        // `CLSID_D2D1ColorMatrix` (`CLAMP_OUTPUT = FALSE`, alpha unscaled)
        // so scRGB 1.0 = 80 nit maps user SDR white (and background) to the
        // actual OS SDR white level while preserving >1.0 HDR highlights and
        // <0.0 wide-gamut values without ColorManagement or SDR clamping.
        if arm == DisplayArm::ScRgbDirect {
            let scale = hdr_sdr_white_scale_from_mscale(hdr_white_mscale).ok_or_else(|| {
                format!("invalid HDR SDR white level mscale={hdr_white_mscale} for ScRgbDirect")
            })?;
            let (cm, effect_image) =
                self.create_hdr_white_scale_effect(&intermediate_img, scale)?;
            return Ok(EffectGraph {
                intermediate: intermediate_img,
                effect_image,
                _effects: vec![cm],
                _src_ctx: None,
                _dst_ctx: None,
                built_for: (w, h, space, arm, EffectChain::default(), hdr_white_mscale),
            });
        }
        // The user chain's stage (#183, ADR 0006 D4): wired BEFORE the
        // ColorManagement effect, so the convolution runs in the master's
        // gamma-like encoding domain on every arm (BGRA8 code values /
        // gamma-sRGB f16 / the same f16 layout for F16P3 — after the CM
        // the AC arm would convolve in linear scRGB, a different look per
        // arm). An empty chain skips the block entirely: the wiring below
        // is the pre-#183 graph byte-for-byte.
        let mut effects: Vec<ID2D1Effect> = Vec::new();
        let mut chain_tail: Option<ID2D1Image> = None;
        if chained {
            // The chain's fixed stage order: sharpen → white balance →
            // contrast → [ColorManagement] (#185/#191/#193). A stage at 0
            // is ABSENT, not present-at-zero — the zero-perturbation
            // contract keeps off bit-identical to the effect's absence per
            // stage. The stages commute visually (a convolution and two
            // channel mixers); the fixed order makes the graph's identity
            // deterministic.
            let sharpen_img: Option<ID2D1Image> = if chain.sharpen != 0 {
                // SAFETY: the context is live; the CLSID is a static constant.
                let sharpen = unsafe { self.context.CreateEffect(&CLSID_D2D1Sharpen) }
                    .map_err(|e| format!("CreateEffect(Sharpen) failed: {e}"))?;
                // #187's fault seam (ADR 0006 D9): a consumed count refuses
                // the build AFTER the create genuinely succeeded — the Err
                // arm of `ensure_effect_graph` drops the chain for the
                // session, and the next paint collapses onto the chain-less
                // shape. The smoke pin drives exactly that hand-off. Inert
                // unless RIVIV_FAULT armed a count. With both stages on this
                // is the block's first create; a wb-only chain meets the
                // same seam at its own create below (#191).
                if crate::fault::consume_chain_build() {
                    return Err(
                        "fault-injected effect chain build failure (RIVIV_FAULT seam)".to_string(),
                    );
                }
                // SAFETY: property writes on the live effect; FLOAT
                // properties take 4 bytes; sharpness ≤ 10.0 and threshold
                // 0.0 sit inside the docs enum page's domains (ADR 0006
                // D6).
                unsafe {
                    let sharpness = f32::from(chain.sharpen);
                    sharpen
                        .SetValue(
                            D2D1_SHARPEN_PROP_SHARPNESS,
                            D2D1_PROPERTY_TYPE_FLOAT,
                            &sharpness.to_ne_bytes(),
                        )
                        .map_err(|e| format!("SetValue(sharpness) failed: {e}"))?;
                    let threshold = 0.0f32;
                    sharpen
                        .SetValue(
                            D2D1_SHARPEN_PROP_THRESHOLD,
                            D2D1_PROPERTY_TYPE_FLOAT,
                            &threshold.to_ne_bytes(),
                        )
                        .map_err(|e| format!("SetValue(threshold) failed: {e}"))?;
                    // Input 0 = the intermediate (the chain's head); the
                    // effect holds its own reference.
                    sharpen.SetInput(0, Some(&intermediate_img), false);
                }
                let img: ID2D1Image = sharpen
                    .cast()
                    .map_err(|e| format!("cast sharpen to ID2D1Image failed: {e}"))?;
                effects.push(sharpen);
                Some(img)
            } else {
                None
            };
            let white_balance_img: Option<ID2D1Image> = if chain.white_balance != 0 {
                // SAFETY: the context is live; the GUID is the transcribed
                // header constant above (a Win10 built-in effect).
                let white_balance =
                    unsafe { self.context.CreateEffect(&CLSID_D2D1_TEMPERATURE_TINT) }
                        .map_err(|e| format!("CreateEffect(TemperatureTint) failed: {e}"))?;
                if sharpen_img.is_none() {
                    // #187's seam for the wb-only chain: this create is the
                    // block's first — the identical after-create refusal
                    // contract as the sharpen arm above.
                    if crate::fault::consume_chain_build() {
                        return Err(
                            "fault-injected effect chain build failure (RIVIV_FAULT seam)"
                                .to_string(),
                        );
                    }
                }
                // SAFETY: property writes on the live effect; FLOAT
                // properties take 4 bytes; temperature ∈ −1.0..1.0 (the int
                // scale over ten) and tint 0.0 sit inside the docs enum
                // page's domains (#191, the D6 source-of-truth shape).
                unsafe {
                    let temperature = f32::from(chain.white_balance) / 10.0;
                    white_balance
                        .SetValue(
                            D2D1_TEMPERATUREANDTINT_PROP_TEMPERATURE,
                            D2D1_PROPERTY_TYPE_FLOAT,
                            &temperature.to_ne_bytes(),
                        )
                        .map_err(|e| format!("SetValue(temperature) failed: {e}"))?;
                    let tint = 0.0f32;
                    white_balance
                        .SetValue(
                            D2D1_TEMPERATUREANDTINT_PROP_TINT,
                            D2D1_PROPERTY_TYPE_FLOAT,
                            &tint.to_ne_bytes(),
                        )
                        .map_err(|e| format!("SetValue(tint) failed: {e}"))?;
                    // Input 0 = the chain's running tail — the sharpen
                    // output when that stage runs, else the intermediate
                    // head; the effect holds its own reference.
                    let head: &ID2D1Image = sharpen_img.as_ref().unwrap_or(&intermediate_img);
                    white_balance.SetInput(0, Some(head), false);
                }
                let img: ID2D1Image = white_balance
                    .cast()
                    .map_err(|e| format!("cast white balance to ID2D1Image failed: {e}"))?;
                effects.push(white_balance);
                Some(img)
            } else {
                None
            };
            let contrast_img: Option<ID2D1Image> = if chain.contrast != 0 {
                // SAFETY: the context is live; the CLSID is the crate's
                // own export (a Win10 built-in effect, nothing
                // transcribed — #193).
                let contrast = unsafe { self.context.CreateEffect(&CLSID_D2D1Contrast) }
                    .map_err(|e| format!("CreateEffect(Contrast) failed: {e}"))?;
                if sharpen_img.is_none() && white_balance_img.is_none() {
                    // #187's seam for the contrast-only chain: this create
                    // is the block's first — the identical after-create
                    // refusal contract as the arms above.
                    if crate::fault::consume_chain_build() {
                        return Err(
                            "fault-injected effect chain build failure (RIVIV_FAULT seam)"
                                .to_string(),
                        );
                    }
                }
                // SAFETY: property writes on the live effect; FLOAT and
                // BOOL properties take 4 bytes each; contrast ∈ −1.0..1.0
                // (the int scale over ten) sits inside the docs enum
                // page's domain and clamp_input FALSE is that page's
                // default (#193, the D6 source-of-truth shape).
                unsafe {
                    let contrast_value = f32::from(chain.contrast) / 10.0;
                    contrast
                        .SetValue(
                            D2D1_CONTRAST_PROP_CONTRAST,
                            D2D1_PROPERTY_TYPE_FLOAT,
                            &contrast_value.to_ne_bytes(),
                        )
                        .map_err(|e| format!("SetValue(contrast) failed: {e}"))?;
                    let clamp_input: u32 = 0;
                    contrast
                        .SetValue(
                            D2D1_CONTRAST_PROP_CLAMP_INPUT,
                            D2D1_PROPERTY_TYPE_BOOL,
                            &clamp_input.to_ne_bytes(),
                        )
                        .map_err(|e| format!("SetValue(clamp_input) failed: {e}"))?;
                    // Input 0 = the chain's running tail — the wb or
                    // sharpen output when those stages run, else the
                    // intermediate head; the effect holds its own
                    // reference.
                    let head: &ID2D1Image = white_balance_img
                        .as_ref()
                        .or(sharpen_img.as_ref())
                        .unwrap_or(&intermediate_img);
                    contrast.SetInput(0, Some(head), false);
                }
                let img: ID2D1Image = contrast
                    .cast()
                    .map_err(|e| format!("cast contrast to ID2D1Image failed: {e}"))?;
                effects.push(contrast);
                Some(img)
            } else {
                None
            };
            chain_tail = contrast_img.or(white_balance_img).or(sharpen_img);
        }
        // The CM-less form's early exit (#183): a Direct arm reaches here
        // only WITH a chain (the gate above), and its tail is the graph's
        // whole output — no ColorManagement stage, no contexts.
        if matches!(arm, DisplayArm::Direct) {
            return Ok(EffectGraph {
                intermediate: intermediate_img,
                effect_image: chain_tail.expect("the gate passes a Direct arm only with a chain"),
                _effects: effects,
                _src_ctx: None,
                _dst_ctx: None,
                built_for: (w, h, space, arm, chain, 0),
            });
        }
        // SAFETY: the context is live; the CLSID is a static constant.
        let effect = unsafe { self.context.CreateEffect(&CLSID_D2D1ColorManagement) }
            .map_err(|e| format!("CreateEffect(ColorManagement) failed: {e}"))?;
        // The SOURCE context: the master's space decides (simple sRGB for
        // the narrow masters, CUSTOM + the container bytes for F16P3).
        let src_ctx = match space {
            ContentSpace::Srgb | ContentSpace::F16Srgb => {
                // SAFETY: the context is live; the enum is a plain value;
                // no custom profile bytes for the simple-space form.
                unsafe { self.context.CreateColorContext(D2D1_COLOR_SPACE_SRGB, None) }
                    .map_err(|e| format!("CreateColorContext(sRGB) failed: {e}"))?
            }
            ContentSpace::F16P3 => {
                // SAFETY: the context is live; the profile bytes are the
                // process-wide P3 container (static, outlives the call).
                unsafe {
                    self.context.CreateColorContext(
                        D2D1_COLOR_SPACE_CUSTOM,
                        Some(crate::icm::p3_destination_profile()),
                    )
                }
                .map_err(|e| format!("CreateColorContext(P3 container) failed: {e}"))?
            }
            ContentSpace::F16ScRgbHdr => {
                return Err(
                    "effect graph cannot serve F16ScRgbHdr — direct scRGB arm wiring bug".into(),
                );
            }
        };
        // The DESTINATION context: the arm decides.
        let dst_ctx = match arm {
            DisplayArm::SrgbToDisplay | DisplayArm::P3ToDisplay => {
                let profile = profile.ok_or("effect wanted but the judge carried no profile")?;
                let profile_name = windows::core::HSTRING::from(profile.as_os_str());
                // SAFETY: the context is live; the path string outlives the call.
                unsafe { self.context.CreateColorContextFromFilename(&profile_name) }.map_err(
                    |e| {
                        format!(
                            "CreateColorContextFromFilename({}) failed: {e}",
                            profile.display()
                        )
                    },
                )?
            }
            DisplayArm::P3ToSrgb => {
                // SAFETY: the context is live; the enum is a plain value.
                unsafe { self.context.CreateColorContext(D2D1_COLOR_SPACE_SRGB, None) }
                    .map_err(|e| format!("CreateColorContext(sRGB destination) failed: {e}"))?
            }
            DisplayArm::P3ToScRgb => {
                // SAFETY: the context is live; the enum is a plain value
                // (the P-B-probed scRGB destination form).
                unsafe {
                    self.context
                        .CreateColorContext(D2D1_COLOR_SPACE_SCRGB, None)
                }
                .map_err(|e| format!("CreateColorContext(scRGB) failed: {e}"))?
            }
            // The gate and the CM-less early exit above kept these arms
            // out of here; this branch is the unreachable-cell defense.
            DisplayArm::Direct | DisplayArm::ScRgbDirect | DisplayArm::WideBlank => {
                return Err(format!(
                    "effect graph cannot serve the {arm:?} arm — display intent wiring bug"
                ));
            }
        };
        // The property writes: COLOR_CONTEXT-typed properties (the SDK's
        // "Property Type: ID2D1ColorContext *" — registered as
        // D2D1_PROPERTY_TYPE_COLOR_CONTEXT, verified by the #130 probe:
        // IUNKNOWN answers E_INVALIDARG) take the interface pointer value
        // as their bytes; ENUM-typed ones take the i32 value (u32 width
        // here, same 4 bytes).
        // SAFETY: property setters on the live effect; each slice's
        // width matches its declared property type; the contexts outlive
        // the calls (held by the returned graph).
        unsafe {
            let src_raw = src_ctx.as_raw() as usize;
            effect
                .SetValue(
                    D2D1_COLORMANAGEMENT_PROP_SOURCE_COLOR_CONTEXT,
                    D2D1_PROPERTY_TYPE_COLOR_CONTEXT,
                    &src_raw.to_ne_bytes(),
                )
                .map_err(|e| format!("SetValue(source context) failed: {e}"))?;
            let dst_raw = dst_ctx.as_raw() as usize;
            effect
                .SetValue(
                    D2D1_COLORMANAGEMENT_PROP_DESTINATION_COLOR_CONTEXT,
                    D2D1_PROPERTY_TYPE_COLOR_CONTEXT,
                    &dst_raw.to_ne_bytes(),
                )
                .map_err(|e| format!("SetValue(destination context) failed: {e}"))?;
            for index in [
                D2D1_COLORMANAGEMENT_PROP_SOURCE_RENDERING_INTENT,
                D2D1_COLORMANAGEMENT_PROP_DESTINATION_RENDERING_INTENT,
            ] {
                effect
                    .SetValue(
                        index,
                        D2D1_PROPERTY_TYPE_ENUM,
                        &D2D1_COLORMANAGEMENT_RENDERING_INTENT_RELATIVE_COLORIMETRIC.to_ne_bytes(),
                    )
                    .map_err(|e| format!("SetValue(rendering intent {index}) failed: {e}"))?;
            }
            effect
                .SetValue(
                    D2D1_COLORMANAGEMENT_PROP_ALPHA_MODE,
                    D2D1_PROPERTY_TYPE_ENUM,
                    &D2D1_COLORMANAGEMENT_ALPHA_MODE_PREMULTIPLIED.to_ne_bytes(),
                )
                .map_err(|e| format!("SetValue(alpha mode) failed: {e}"))?;
            effect
                .SetValue(
                    D2D1_COLORMANAGEMENT_PROP_QUALITY,
                    D2D1_PROPERTY_TYPE_ENUM,
                    &D2D1_COLORMANAGEMENT_QUALITY_BEST.to_ne_bytes(),
                )
                .map_err(|e| format!("SetValue(quality) failed: {e}"))?;
            // Input 0 = the user chain's tail when the chain ran, the
            // intermediate itself otherwise (the effect holds its own
            // reference); no invalidation flag.
            effect.SetInput(
                0,
                Some(chain_tail.as_ref().unwrap_or(&intermediate_img)),
                false,
            );
        }
        let mut effect_image: ID2D1Image = effect
            .cast()
            .map_err(|e| format!("cast effect to ID2D1Image failed: {e}"))?;
        effects.push(effect);
        // Under Windows HDR active mode (`hdr_active == true`, `hdr_white_mscale > 1000`),
        // `ColorManagement(P3 -> scRGB)` emits linear scRGB where white = 1.0 = 80 nit.
        // Append the linear RGB white-level scale (`sdr_white_nits / 80.0`,
        // `CLAMP_OUTPUT = FALSE`, alpha unscaled) so Display P3 SDR/WCG images and
        // their backgrounds match OS SDR white (e.g. 220 nit -> 2.75) instead of
        // rendering dimmed at 80 nit. Under ACM-SDR (`hdr_white_mscale == 0`) or
        // 80-nit HDR (`1000`), skip the extra effect (bit-identical to pre-#241).
        if arm == DisplayArm::P3ToScRgb
            && hdr_white_mscale > crate::display_profile::MIN_VALID_SDR_WHITE_MSCALE
            && let Some(scale) = hdr_sdr_white_scale_from_mscale(hdr_white_mscale)
        {
            let (cm, scaled_img) = self.create_hdr_white_scale_effect(&effect_image, scale)?;
            effects.push(cm);
            effect_image = scaled_img;
        }
        let built_mscale = if arm == DisplayArm::P3ToScRgb {
            hdr_white_mscale
        } else {
            0
        };
        Ok(EffectGraph {
            intermediate: intermediate_img,
            effect_image,
            _effects: effects,
            _src_ctx: Some(src_ctx),
            _dst_ctx: Some(dst_ctx),
            built_for: (w, h, space, arm, chain, built_mscale),
        })
    }

    /// The scene body both pass shapes share (design §4: the letterbox IS
    /// the Clear; the tile loop's clip pairs stay balanced). The CLEAR
    /// COLOR arrives precomputed (the direct passes pass a FACE-corrected
    /// color, the effect's phase-1 passes code values into the
    /// intermediate — see [`bg_color_f_for_face`]); no Begin/EndDraw here
    /// — the caller owns the target switch and the bracket; nothing here
    /// reports an error.
    fn draw_scene(&self, clear: D2D1_COLOR_F, plan: Option<&DrawPlan>) {
        // SAFETY: the context and (when the scene draws) the uploaded
        // bitmaps are live (the stack holds them; `prepare` only ever
        // replaces a bitmap while no draw is running); every
        // rectangle/parameter outlives the calls; nothing pumps. The
        // clip pairs below stay balanced, so EndDraw never runs with a
        // clip still open (D2D rejects that).
        unsafe {
            self.context.Clear(Some(&clear));
            if let Some(plan) = plan
                && plan.rw > 0
                && plan.rh > 0
            {
                // i32 → f32 is exact in this range (the integer-rect
                // five-piece clause keeps the values small).
                let dest = D2D_RECT_F {
                    left: plan.dx as f32,
                    top: plan.dy as f32,
                    right: (plan.dx + plan.rw) as f32,
                    bottom: (plan.dy + plan.rh) as f32,
                };
                match &self.scene {
                    Scene::Clear => {}
                    Scene::Base { w, h, .. } => {
                        if let Some(bitmap) = self.bitmap.as_ref() {
                            let src = D2D_RECT_F {
                                left: 0.0,
                                top: 0.0,
                                right: *w as f32,
                                bottom: *h as f32,
                            };
                            // Full source rect, no perspective: the dest
                            // rect carries the whole view math (unit PIXELS
                            // + identity transform).
                            self.context.DrawBitmap(
                                bitmap,
                                Some(&dest),
                                1.0,
                                plan.interp,
                                Some(&src),
                                None,
                            );
                        }
                    }
                    Scene::Tiles { quads, .. } => {
                        for quad in quads {
                            let Some(bitmap) = self.tiles.get(&quad.key) else {
                                continue; // not resident: the clear stands
                            };
                            let clip = D2D_RECT_F {
                                left: quad.clip.x as f32,
                                top: quad.clip.y as f32,
                                right: quad.clip.right() as f32,
                                bottom: quad.clip.bottom() as f32,
                            };
                            // ALIASED: a half-covered clip edge pixel would
                            // blend with the neighbour tile's write and
                            // break the exact partition.
                            self.render_target
                                .PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_ALIASED);
                            // Sub-pixel, never truncated: the resampler derives
                            // its scale/offset from these edges, and an integer
                            // rect would drift the phase per tile (the ±1 shading
                            // difference the plan math measures).
                            let tile_dest = D2D_RECT_F {
                                left: quad.dest.x,
                                top: quad.dest.y,
                                right: quad.dest.right(),
                                bottom: quad.dest.bottom(),
                            };
                            let tile_src = D2D_RECT_F {
                                left: 0.0,
                                top: 0.0,
                                right: quad.src.w as f32,
                                bottom: quad.src.h as f32,
                            };
                            // The haloed source maps through the SAME
                            // global projection as the untiled draw, so the
                            // resampler's phase matches; the clip hides the
                            // halo's edge-clamped samples.
                            self.context.DrawBitmap(
                                bitmap,
                                Some(&tile_dest),
                                1.0,
                                plan.interp,
                                Some(&tile_src),
                                None,
                            );
                            self.render_target.PopAxisAlignedClip();
                        }
                    }
                }
            }
        } // the unsafe scene block
    }

    /// One BeginDraw→scene→EndDraw pass — the ONE scene body the present
    /// paths and the dump share (external review AI2: a duplicated
    /// sequence here would let paint-path drift go invisible to the L0
    /// channel). The EndDraw HRESULT is the sole error channel
    /// (BeginDraw/DrawBitmap report nothing themselves). #156: the pass
    /// SHAPE follows the synced arm — the two-phase effect pass for the
    /// effect arms when the graph is usable, the direct pass otherwise
    /// (Direct, an unsynced intent, or a NARROW construction failure —
    /// content visible untransformed beats blank, #130's contract,
    /// byte-for-byte). The WIDE arms never degrade to a direct content
    /// draw (D6: P3 halves as raw output = fake color): a wide graph
    /// failure reports the no-present failure instead, and the face-arm
    /// gate below blanks anything that does not match the face.
    fn draw_pass(&mut self, bg: [u8; 3], plan: Option<&DrawPlan>) -> Result<(), DrawFailure> {
        // #172's fault seam: a consumed count reclassifies this
        // about-to-succeed pass as a device loss raised at draw entry —
        // the stderr line, the verdict and the rebuild downstream are the
        // real machinery (nothing was drawn, so there is no mid-bracket
        // state to restore; the ladder drops and rebuilds the whole stack
        // either way). Inert unless RIVIV_FAULT armed a count.
        if crate::fault::consume_device_loss() {
            return Err(DrawFailure::Renderer(windows::core::Error::from_hresult(
                DXGI_ERROR_DEVICE_REMOVED,
            )));
        }
        // SAFETY: read-only target-size query on the live context (the
        // target is the swapchain's bitmap on entry — set by
        // create/resize and restored by every effect-pass exit).
        let size = unsafe { self.context.GetPixelSize() };
        // The current arm (Copy — read before the &mut borrow the ensure
        // call takes).
        let arm = self.current_arm();
        // The graph's space input: a CONTENT frame carries the prepare
        // stamp (#143), but a BLANK (plan-less) draw has no master
        // behind it — the stamp may describe a dead frame (a wide
        // master's stamp surviving clear_display_state while the arm
        // already answers the now-narrow session, external review P1).
        // Blanks read the ARM'S OWN implication instead, the one input
        // that always reads the current class.
        let frame_space = if plan.is_none() {
            crate::transform_stage::arm_master_space(arm)
        } else {
            self.frame_space
        };
        // The face-arm gate FIRST: a (face, arm) mismatch (a dying
        // session's windows, or WideBlank's own contract) draws the blank
        // letterbox — no content, in any shape, ever reaches a face its
        // declaration does not match.
        if !self.face_allows_content(arm) {
            return self.direct_pass(bg, None);
        }
        // #183: the pass SHAPE comes from the decision table now — a
        // dimension orthogonal to the arm (`transform_stage::pass_shape`).
        // An empty chain keeps every arm on its pre-#183 shape (the
        // zero-perturbation contract); a chain forces the two-stage form
        // on the hardware Direct arm; WARP's inherited exclusion (#127,
        // O3=B) is a table row, not a scattered arm here.
        match (
            crate::transform_stage::pass_shape(self.backend_kind, arm, self.display.chain),
            arm,
        ) {
            // The blank contract stays arm-local: no content in any shape
            // (the face gate above already catches WideBlank; this keeps
            // the contract even if that ever changes).
            (_, DisplayArm::WideBlank) => self.direct_pass(bg, None),
            (PassShape::Direct, _) => self.direct_pass(bg, plan),
            // The narrow contract (#130, unchanged; #183 extends it to the
            // chain-only Direct form — content visible without the effect
            // beats blank): draw direct on a build failure, the ratchet
            // counts the failure (already recorded).
            (PassShape::TwoStage, DisplayArm::Direct | DisplayArm::SrgbToDisplay) => {
                if self.ensure_effect_graph(size.width, size.height, frame_space) {
                    self.effect_pass(bg, plan)
                } else {
                    self.direct_pass(bg, plan)
                }
            }
            // A wide graph that will not build: NO present, NO direct
            // draw (fake color is the one forbidden outcome) — the
            // failure is recorded with the arm's class; the ratchets
            // take it from here.
            (PassShape::TwoStage, _) => {
                if self.ensure_effect_graph(size.width, size.height, frame_space) {
                    self.effect_pass(bg, plan)
                } else {
                    Err(DrawFailure::EffectNotBuilt)
                }
            }
        }
    }

    /// The face-arm gate (D6's never-fake-color invariant, ONE copy):
    /// content may reach the target only through an arm that matches the
    /// face — the narrow direct/effect arms and the legacy-wide arms on
    /// the legacy face, the scRGB arm on the AC face. Every mismatch
    /// (reachable only in a dying session's windows, when a face rebuild
    /// has failed and a fatal is pending) draws the blank letterbox
    /// instead of mis-declared content; `WideBlank` is blank by
    /// contract. The D6 invariant this enforces: the AC face never takes
    /// non-scRGB content, EVER.
    fn face_allows_content(&self, arm: DisplayArm) -> bool {
        matches!(
            (self.face, arm),
            (
                OutputSurface::Legacy,
                DisplayArm::Direct
                    | DisplayArm::SrgbToDisplay
                    | DisplayArm::P3ToSrgb
                    | DisplayArm::P3ToDisplay
            ) | (
                OutputSurface::AcScRgb,
                DisplayArm::P3ToScRgb | DisplayArm::ScRgbDirect
            )
        )
    }

    /// The direct pass: BeginDraw → face-corrected Clear → scene →
    /// EndDraw. The Clear color follows the FACE (P-C: an FP16 scRGB
    /// target receives LINEAR values — a code-value letterbox would glow;
    /// the legacy face's bytes are the pre-#156 ones verbatim). The
    /// face-arm gate lives in `draw_pass` — this pass receives an already
    /// gated plan (a mismatch arrives as `None`, the blank letterbox).
    fn direct_pass(&mut self, bg: [u8; 3], plan: Option<&DrawPlan>) -> Result<(), DrawFailure> {
        let clear = bg_color_f_for_face_scaled(bg, self.face, self.current_hdr_white_mscale());
        // SAFETY: same liveness contract as every pass — the context and
        // (when the scene draws) the uploaded bitmaps are live; every
        // rectangle/parameter outlives the calls; nothing pumps.
        unsafe {
            self.context.BeginDraw();
            self.draw_scene(clear, plan);
            self.context
                .EndDraw(None, None)
                .map_err(DrawFailure::Renderer)
        }
    }

    /// The two-phase effect pass: the scene composites into the
    /// intermediate, then the ColorManagement effect draws the transform
    /// into the swapchain target (the post-composition viewport pass,
    /// AI1's ruling). Every non-loss error inside this pass is the
    /// ratchet's feed, never the ladder's — a driver refusing the graph
    /// must not fatal the renderer (#130). The intermediate's Clear uses
    /// CODE VALUES ([`bg_color_f`]) — it is an ordinary f16/BGRA bitmap
    /// the effect re-interprets through its color contexts; only the
    /// direct passes' target-facing Clear is face-corrected. The AC arm's
    /// phase 2 carries the P-E-probed Flush BEFORE EndDraw (this driver
    /// answers D2DERR_WRONG_STATE for a post-EndDraw Flush); the legacy
    /// pass shapes stay flush-free (#130's byte-identical form). The
    /// target is restored on every exit so a later direct pass never
    /// draws into the stale intermediate.
    fn effect_pass(&mut self, bg: [u8; 3], plan: Option<&DrawPlan>) -> Result<(), DrawFailure> {
        // #172's fault seam: a consumed count refuses the pass before any
        // bracket opens — the failure routes with the CURRENT arm's class
        // (AcFace on the scRGB arm, WideLegacy on the legacy wide arms),
        // exactly like a real two-phase failure. E_FAIL is not a loss
        // code, so it can never leak into the ladder. Inert unless armed.
        if crate::fault::consume_effect() {
            return Err(DrawFailure::Effect(windows::core::Error::from_hresult(
                windows::core::HRESULT(0x8000_4005u32 as i32),
            )));
        }
        // The caller's ensure_effect_graph just proved the graph alive.
        let graph = self.display.graph.as_ref().expect("graph ensured");
        let arm = self.current_arm();
        // SAFETY: the graph, context and (when the scene draws) the
        // uploaded bitmaps are live (the stack holds them; `prepare` only
        // ever replaces a bitmap while no draw is running); every
        // rectangle/parameter outlives the calls; nothing pumps. Phase 1
        // binds the intermediate (a plain TARGET bitmap the stack owns),
        // draws the composite, and closes the bracket; phase 2 rebinds
        // the swapchain target, draws the effect image (live — the graph
        // holds it) at 1:1 (no target offset, no source rect — the
        // intermediate is viewport-sized, so the effect's interpolation
        // never resamples; composite SOURCE_OVER over the cleared target
        // with an opaque source — alpha 1 everywhere, the composite's
        // opaque background), flushes when the arm is the AC one (the
        // P-E timing contract), and closes the bracket again.
        unsafe {
            // Phase 1: the composite, into the intermediate.
            self.context.SetTarget(Some(&graph.intermediate));
            self.context.BeginDraw();
            self.draw_scene(intermediate_clear_color(bg, arm), plan);
            if let Err(e) = self.context.EndDraw(None, None) {
                let failure = DrawFailure::classify(e);
                self.restore_target();
                return Err(failure);
            }
            // Phase 2: the transform, into the swapchain target.
            // DrawImage reports nothing itself (the D2D contract:
            // command-level errors surface at EndDraw) — the bracket
            // completes unconditionally and EndDraw carries the verdict.
            self.context.SetTarget(self.target.as_ref());
            self.context.BeginDraw();
            self.context.DrawImage(
                &graph.effect_image,
                None,
                None,
                D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                D2D1_COMPOSITE_MODE_SOURCE_OVER,
            );
            if matches!(arm, DisplayArm::P3ToScRgb | DisplayArm::ScRgbDirect) {
                // The P-E probe's timing contract: BeginDraw→Draw→Flush→
                // EndDraw. A Flush failure classifies exactly like an
                // EndDraw one (loss → the ladder; anything else → the
                // ratchets).
                if let Err(e) = self.context.Flush(None, None) {
                    let failure = DrawFailure::classify(e);
                    self.restore_target();
                    return Err(failure);
                }
            }
            if let Err(e) = self.context.EndDraw(None, None) {
                let failure = DrawFailure::classify(e);
                self.restore_target();
                return Err(failure);
            }
        }
        Ok(())
    }

    /// Rebinds the swapchain target after an effect-pass failure (the
    /// failed phase may have died with the intermediate still bound).
    fn restore_target(&self) {
        // SAFETY: plain rebind on the live context; the target reference
        // is the stack's own (create/resize proved it valid).
        unsafe {
            self.context.SetTarget(self.target.as_ref());
        }
    }

    /// Classify one EndDraw failure through the shared table: loss codes
    /// take the ladder, everything else is the DEFERRED FATAL (#90: the
    /// old code degraded the session to the GDI arm; with that arm gone
    /// there is no recovery below this stack — the caller latches
    /// `gpu_pending_fatal` and the modal fires after the paint borrow
    /// drops; external review AI2 P1 first separated these classes).
    fn enddraw_outcome(&self, e: windows::core::Error) -> PaintOutcome {
        let hr = e.code();
        if is_device_loss(hr) {
            eprintln!("riviv: EndDraw failed ({e}) — device loss ladder");
            PaintOutcome::DeviceLost
        } else {
            eprintln!(
                "riviv: EndDraw failed ({e}) — unrecoverable renderer error, no fallback renderer left"
            );
            PaintOutcome::Unrecoverable { hr: hr.0 }
        }
    }

    /// The #82 evidence line for the close path: the byte ledger plus this
    /// frame's level/tile count — `None` when the tile path never ran (an
    /// ordinary session's stderr stays clean).
    pub(crate) fn stats_line(&self) -> Option<String> {
        if self.ledger.tile_uploads == 0
            && self.ledger.mip_builds == 0
            && self.forced_edge.is_none()
        {
            return None;
        }
        let (level, tiles) = match &self.scene {
            Scene::Tiles { level, quads } => (*level, quads.len()),
            Scene::Base { level, .. } => (*level, 0),
            Scene::Clear => (0, 0),
        };
        Some(self.ledger.stats_line(level, tiles))
    }

    /// One blank-letterbox frame: the scene pass plus Present.
    /// The degenerate-image arm of the paint (and the upload-failure
    /// degrade: the previous frame must not linger behind a failed adopt).
    fn present_clear(&mut self, bg: [u8; 3]) -> PaintOutcome {
        match self.draw_pass(bg, None) {
            Ok(()) => self.present_with_diag("clear", None),
            Err(e) => self.draw_failure_outcome(e),
        }
    }

    /// One frame: the scene pass (the letterbox IS the Clear — the
    /// background fills the whole viewport in one call, design §4) plus
    /// Present(0,0). The rw>0&&rh>0 guard lives in the shared pass.
    fn draw_frame(&mut self, plan: &DrawPlan) -> PaintOutcome {
        match self.draw_pass(plan.bg, Some(plan)) {
            Ok(()) => self.present_with_diag("frame", Some(plan)),
            Err(e) => self.draw_failure_outcome(e),
        }
    }

    /// Normal Present wrapper with opt-in `RIVIV_HDR_DIAG` telemetry.
    /// When `RIVIV_HDR_DIAG` is unset (level 0), forwards straight to
    /// `present(&self.swapchain)` with zero extra allocations or GPU work.
    fn present_with_diag(&mut self, kind: &str, plan: Option<&DrawPlan>) -> PaintOutcome {
        let diag = hdr_diag_level();
        if diag == 0 {
            return present(&self.swapchain);
        }
        self.diag_seq = self.diag_seq.saturating_add(1);
        let arm = self.current_arm();
        let mscale = self.current_hdr_white_mscale();
        let shape = crate::transform_stage::pass_shape(self.backend_kind, arm, self.display.chain);
        // SAFETY: read-only target size query on the live context.
        let px_size = unsafe { self.context.GetPixelSize() };
        let cw = px_size.width;
        let ch = px_size.height;
        // SAFETY: read-only swapchain descriptor query on the live swapchain.
        let sc_desc = unsafe { self.swapchain.GetDesc1() }.ok();
        let (sc_fmt, sc_w, sc_h) = sc_desc.map_or((0, 0, 0), |d| (d.Format.0, d.Width, d.Height));
        let scale = hdr_sdr_white_scale_from_mscale(mscale).unwrap_or(1.0);
        let rect_str = match plan {
            Some(p) => format!("({},{},{}x{})", p.dx, p.dy, p.rw, p.rh),
            None => "none".to_string(),
        };
        if diag >= 2 {
            let sig = (self.face, arm, mscale, cw, ch, plan.is_some());
            if self.diag_seq <= 6 || self.diag_last_sig != Some(sig) {
                self.diag_last_sig = Some(sig);
                self.diag_log_backbuffer_stats(cw, ch, plan, scale);
            }
        }
        // SAFETY: shared reference guarantees swapchain is live; flags 0.
        let hr = unsafe { self.swapchain.Present(0, DXGI_PRESENT(0)) };
        eprintln!(
            "riviv-diag: present seq={} kind={} backend={} face={:?} sc_fmt={} sc={}x{} target={}x{} space={:?} arm={:?} shape={:?} mscale={} scale={:.3} rect={} present_hr={:#010x}",
            self.diag_seq,
            kind,
            self.backend,
            self.face,
            sc_fmt,
            sc_w,
            sc_h,
            cw,
            ch,
            self.frame_space,
            arm,
            shape,
            mscale,
            scale,
            rect_str,
            hr.0 as u32,
        );
        if is_device_loss(hr) {
            PaintOutcome::DeviceLost
        } else if hr.is_err() {
            eprintln!(
                "riviv: Present returned {:#010x} — unrecoverable renderer error, no fallback renderer left",
                hr.0 as u32
            );
            PaintOutcome::Unrecoverable { hr: hr.0 }
        } else {
            PaintOutcome::Painted
        }
    }

    /// Read-only anonymized backbuffer luminance quantiles right before real
    /// `Present(0,0)` (used ONLY when `RIVIV_HDR_DIAG=2`). Does not draw or
    /// mutate the backbuffer.
    fn diag_log_backbuffer_stats(
        &mut self,
        cw: u32,
        ch: u32,
        plan: Option<&DrawPlan>,
        white_scale: f32,
    ) {
        if cw == 0 || ch == 0 {
            return;
        }
        match self.dump_readback(cw, ch) {
            Ok(DumpPixels::ScRgbHalves { w, h, halves }) => {
                let bg_px = (
                    crate::pixels::f16_bits_to_f32(halves[0]),
                    crate::pixels::f16_bits_to_f32(halves[1]),
                    crate::pixels::f16_bits_to_f32(halves[2]),
                    crate::pixels::f16_bits_to_f32(halves[3]),
                );
                let mut non_finite = 0usize;
                let mut bad_alpha = 0usize;
                let mut img_ys: Vec<f32> = Vec::new();
                let (x0, y0, x1, y1) = match plan {
                    Some(p) => (
                        p.dx.clamp(0, w as i32) as u32,
                        p.dy.clamp(0, h as i32) as u32,
                        (p.dx + p.rw).clamp(0, w as i32) as u32,
                        (p.dy + p.rh).clamp(0, h as i32) as u32,
                    ),
                    None => (0, 0, 0, 0),
                };
                for y in 0..h {
                    for x in 0..w {
                        let o = ((y * w + x) as usize) * 4;
                        let r = crate::pixels::f16_bits_to_f32(halves[o]);
                        let g = crate::pixels::f16_bits_to_f32(halves[o + 1]);
                        let b = crate::pixels::f16_bits_to_f32(halves[o + 2]);
                        let a = crate::pixels::f16_bits_to_f32(halves[o + 3]);
                        if !(r.is_finite() && g.is_finite() && b.is_finite() && a.is_finite()) {
                            non_finite += 1;
                            continue;
                        }
                        if (a - 1.0).abs() > 0.02 {
                            bad_alpha += 1;
                        }
                        if x >= x0 && x < x1 && y >= y0 && y < y1 {
                            let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                            img_ys.push(lum);
                        }
                    }
                }
                if img_ys.is_empty() {
                    eprintln!(
                        "riviv-diag: pre_present_fp16 seq={} bg_abs=({:.4},{:.4},{:.4},a={:.4}) non_finite={} bad_alpha={} img_px=0",
                        self.diag_seq, bg_px.0, bg_px.1, bg_px.2, bg_px.3, non_finite, bad_alpha
                    );
                } else {
                    img_ys.sort_by(|a, b| a.total_cmp(b));
                    let n = img_ys.len();
                    let q = |p: f64| img_ys[((n - 1) as f64 * p).round() as usize];
                    let p10 = q(0.10);
                    let p50 = q(0.50);
                    let p95 = q(0.95);
                    let p99 = q(0.99);
                    let ymax = img_ys[n - 1];
                    let ws = white_scale.max(1e-6);
                    let gt_sdr = img_ys.iter().filter(|&&y| y > ws * 1.005).count();
                    let gt_80 = img_ys.iter().filter(|&&y| y > 1.005).count();
                    eprintln!(
                        "riviv-diag: pre_present_fp16 seq={} bg_abs=({:.4},{:.4},{:.4},a={:.4}) non_finite={} bad_alpha={} img_px={} absY(p10={:.4},p50={:.4},p95={:.4},p99={:.4},max={:.4}) relY(p10={:.4},p50={:.4},p95={:.4},p99={:.4},max={:.4}) gt_sdr_white={:.2}% gt_80nit={:.2}% max_sig_nit={:.1}",
                        self.diag_seq,
                        bg_px.0,
                        bg_px.1,
                        bg_px.2,
                        bg_px.3,
                        non_finite,
                        bad_alpha,
                        n,
                        p10,
                        p50,
                        p95,
                        p99,
                        ymax,
                        p10 / ws,
                        p50 / ws,
                        p95 / ws,
                        p99 / ws,
                        ymax / ws,
                        100.0 * gt_sdr as f64 / n as f64,
                        100.0 * gt_80 as f64 / n as f64,
                        ymax * 80.0,
                    );
                }
            }
            Ok(DumpPixels::Rgba8 { w, h, rgba }) => {
                let bg_px = (rgba[0], rgba[1], rgba[2], rgba[3]);
                let (x0, y0, x1, y1) = match plan {
                    Some(p) => (
                        p.dx.clamp(0, w as i32) as u32,
                        p.dy.clamp(0, h as i32) as u32,
                        (p.dx + p.rw).clamp(0, w as i32) as u32,
                        (p.dy + p.rh).clamp(0, h as i32) as u32,
                    ),
                    None => (0, 0, 0, 0),
                };
                let mut img_ys: Vec<f32> = Vec::new();
                for y in y0..y1 {
                    for x in x0..x1 {
                        let o = ((y * w + x) as usize) * 4;
                        let r = crate::pixels::srgb_decode(f32::from(rgba[o]) / 255.0);
                        let g = crate::pixels::srgb_decode(f32::from(rgba[o + 1]) / 255.0);
                        let b = crate::pixels::srgb_decode(f32::from(rgba[o + 2]) / 255.0);
                        img_ys.push(0.2126 * r + 0.7152 * g + 0.0722 * b);
                    }
                }
                if img_ys.is_empty() {
                    eprintln!(
                        "riviv-diag: pre_present_rgba8 seq={} bg_u8=({},{},{},a={}) img_px=0",
                        self.diag_seq, bg_px.0, bg_px.1, bg_px.2, bg_px.3
                    );
                } else {
                    img_ys.sort_by(|a, b| a.total_cmp(b));
                    let n = img_ys.len();
                    let q = |p: f64| img_ys[((n - 1) as f64 * p).round() as usize];
                    eprintln!(
                        "riviv-diag: pre_present_rgba8 seq={} bg_u8=({},{},{},a={}) img_px={} linY(p10={:.4},p50={:.4},p95={:.4},max={:.4})",
                        self.diag_seq,
                        bg_px.0,
                        bg_px.1,
                        bg_px.2,
                        bg_px.3,
                        n,
                        q(0.10),
                        q(0.50),
                        q(0.95),
                        img_ys[n - 1],
                    );
                }
            }
            Err(e) => {
                eprintln!(
                    "riviv-diag: pre_present_readback seq={} err={e}",
                    self.diag_seq
                );
            }
        }
    }

    /// The shared error arm of the present paths (#130, #156's classes):
    /// renderer errors keep the existing two-way classification; an
    /// effect-path failure records the ratchet feed TAGGED WITH THE
    /// ARM'S OWN CLASS (the drain routes Narrow/WideLegacy/AcFace) and
    /// reports the no-present outcome (the failed frame's back buffer
    /// content is undefined — the next paint redraws, latched or not).
    /// `EffectNotBuilt` (the wide arms' graph refusal): the detail is
    /// already recorded by `ensure_effect_graph`; this only enforces the
    /// no-present.
    fn draw_failure_outcome(&mut self, failure: DrawFailure) -> PaintOutcome {
        match failure {
            DrawFailure::Renderer(e) => self.enddraw_outcome(e),
            DrawFailure::Effect(e) => {
                let class = self.failure_class();
                self.display
                    .failure
                    .get_or_insert_with(|| (class, format!("display effect draw failed: {e}")));
                PaintOutcome::DisplayEffectFailed
            }
            DrawFailure::EffectNotBuilt => {
                let class = self.failure_class();
                self.display.failure.get_or_insert_with(|| {
                    (
                        class,
                        "display effect graph did not build — frame not drawn".to_string(),
                    )
                });
                PaintOutcome::DisplayEffectFailed
            }
        }
    }

    /// The WM_SIZE chain (design §6): release the target (the ONLY back-
    /// buffer reference — the uploaded frame bitmap survives untouched),
    /// resize the buffers, rebuild the target. Zero sizes (minimized) skip
    /// and keep the old buffers for the restore.
    pub(crate) fn resize(&mut self, wide: u32, high: u32) -> Result<(), String> {
        if wide == 0 || high == 0 {
            return Ok(());
        }
        // Release the target before ResizeBuffers — the documented
        // sequence requires EVERY back-buffer reference gone: the context's
        // own (SetTarget(None) below) and ours (the field drop). The
        // uploaded frame bitmap holds no back-buffer reference and stays.
        // #130: the effect graph's intermediate is viewport-sized — drop
        // the whole graph; the next paint rebuilds it at the new size
        // (the intermediate holds no back-buffer reference either, so the
        // drop is order-free).
        // SAFETY: plain unbind on the live context.
        unsafe {
            self.context.SetTarget(None);
        }
        self.target = None;
        self.display.graph = None;
        // SAFETY: the swapchain is live; buffer count 0 + size 0 + UNKNOWN
        // keep the current buffer count and the window's client size and
        // format; flags 0.
        unsafe {
            self.swapchain
                .ResizeBuffers(0, 0, 0, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))
        }
        .map_err(|e| format!("ResizeBuffers({wide}x{high}) failed: {e}"))?;
        // Defensively re-assert the scRGB color space declaration across
        // ResizeBuffers on the AC face so resizing can never drop or drift it.
        if self.face == OutputSurface::AcScRgb {
            let sc3: IDXGISwapChain3 = self
                .swapchain
                .cast()
                .map_err(|e| format!("resize cast to IDXGISwapChain3 failed: {e}"))?;
            // SAFETY: the QI'd swapchain is live; plain enum value.
            unsafe { sc3.SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709) }
                .map_err(|e| format!("resize SetColorSpace1(scRGB) failed: {e}"))?;
        }
        // SAFETY: read-only buffer query on the live swapchain.
        let surface: IDXGISurface = unsafe { self.swapchain.GetBuffer(0) }
            .map_err(|e| format!("resize GetBuffer(0) failed: {e}"))?;
        // The rebuilt target follows the stack's OWN face (#156): a
        // ResizeBuffers with DXGI_FORMAT_UNKNOWN keeps the creation-time
        // format, so the bitmap must match it (FP16 on the AC arm).
        // SAFETY: the surface is live and buffer-owned; the properties
        // struct is a stack temporary outliving the call.
        let target_bitmap = unsafe {
            self.context.CreateBitmapFromDxgiSurface(
                &surface,
                Some(&bitmap_properties_for(
                    face_format(self.face),
                    D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                )),
            )
        }
        .map_err(|e| format!("resize CreateBitmapFromDxgiSurface failed: {e}"))?;
        // SetTarget takes the parent ID2D1Image (no auto upcast in 0.62).
        let target: ID2D1Image = target_bitmap
            .cast()
            .map_err(|e| format!("resize cast target to ID2D1Image failed: {e}"))?;
        drop(target_bitmap);
        // SAFETY: plain target bind on the live context.
        unsafe {
            self.context.SetTarget(Some(&target));
        }
        self.target = Some(target);
        if hdr_diag_level() >= 1 {
            // SAFETY: read-only descriptor query on the live swapchain.
            let post = unsafe { self.swapchain.GetDesc1() }.ok();
            let (fmt, sw, sh) = post.map_or((0, 0, 0), |d| (d.Format.0, d.Width, d.Height));
            eprintln!(
                "riviv-diag: gpu_resize req={wide}x{high} face={:?} post_fmt={fmt} post_size={sw}x{sh}",
                self.face
            );
        }
        Ok(())
    }

    /// The D2D dump channel (design §9): render the CURRENT scene into the
    /// target — no Present, so a never-shown window dumps identically —
    /// then copy the target into a CPU-readable staging bitmap, Map it and
    /// hand the RGBA bytes back. Runs under the caller's window-state
    /// borrow: the plan and the frame arrive as parameters, this method
    /// never re-enters state_of. Since #82 the giant path renders THROUGH
    /// here too (tiles), so the dump channel covers the whole domain —
    /// and since #90 it is the dump's only channel (a caller without a
    /// live stack has nothing to dump with).
    pub(crate) fn dump(
        &mut self,
        req: DumpRequest,
        diag: Diagnostics,
        src: &mut dyn LevelSource,
    ) -> Result<DumpPixels, String> {
        let DumpRequest {
            cw,
            ch,
            bg,
            frame,
            plan,
        } = req;
        self.forced_edge = diag.tile_edge.filter(|edge| *edge > 0);
        self.scene = Scene::Clear;
        if cw == 0 || ch == 0 {
            return Err(format!("viewport is {cw}x{ch} — nothing to dump"));
        }
        // The readback copies cw×ch out of the TARGET — a stale smaller
        // back buffer (a resize that failed and latched) would zero-fill
        // the staging bitmap and sail through with exit 0 (external review
        // AI2). Validate against the swapchain's actual buffer size first;
        // a mismatch is an error, and the dump channel has no fallback
        // (the automation path fails loud on stderr + exit 2).
        // SAFETY: read-only description query on the live swapchain.
        let desc = unsafe { self.swapchain.GetDesc1() }
            .map_err(|e| format!("dump GetDesc1 failed: {e}"))?;
        if desc.Width != cw || desc.Height != ch {
            return Err(format!(
                "swapchain is {}x{} but the viewport is {cw}x{ch}",
                desc.Width, desc.Height
            ));
        }
        // A frame (and its plan — they arrive together) prepares the draw
        // list through the same ladder the paint uses; nothing at all means
        // the blank letterbox dump.
        match (frame, plan) {
            (Some((frame_gen, wide, high, content_space)), Some(plan)) => {
                self.prepare(frame_gen, (wide, high), content_space, &plan, diag, src)?;
            }
            _ => self.scene = Scene::Clear,
        }
        // The SAME scene pass the present paths run (external review AI2:
        // a duplicated sequence here would let paint-path drift go
        // invisible to the L0 channel) — minus the Present, so a
        // never-shown window dumps identically. #156: the pass shape
        // follows the display arm here too — a transformed screen dumps
        // transformed, or the dump channel would diverge from what the
        // viewport shows. On the AC face the pass runs TWICE: the first
        // is the pipe-compile warm-up (its cost is the driver's, not the
        // steady-state chain), the second is wall-clocked for the P-E
        // throughput evidence line; both must succeed before the readback
        // (a warm-up failure takes the ordinary failure path).
        if self.face == OutputSurface::AcScRgb {
            self.dump_draw_pass(bg, plan.as_ref())?;
            let start = std::time::Instant::now();
            self.dump_draw_pass(bg, plan.as_ref())?;
            let ms = start.elapsed().as_secs_f64() * 1000.0;
            eprintln!("riviv: dump-viewport face=ac-scrgb w={cw} h={ch} ac-draw={ms:.3}ms");
        } else {
            self.dump_draw_pass(bg, plan.as_ref())?;
        }
        // The readback staging bitmap: CPU_READ | CANNOT_DRAW, viewport
        // sized, the face's own format (design §9; the AC arm reads the
        // FP16 halves). The readback plus the decoded copies below are
        // this call's in-flight buffers: the ledger's inflight class
        // covers them, and the peak is what survives the call.
        let inflight = match self.face {
            OutputSurface::Legacy => (cw as u64 * ch as u64 * 4).saturating_mul(2),
            // The AC readback: the staging holds cw*ch*8 bytes of halves
            // (the legacy 4-bytes-per-pixel caliber doubled).
            OutputSurface::AcScRgb => cw as u64 * ch as u64 * 8,
        };
        self.ledger.note_inflight(inflight);
        // The readback tail runs as one unit so the in-flight accounting is
        // restored on EVERY exit: the six failure paths between here and
        // the old success-path reset used to strand the staging bytes in
        // the ledger (external review AI3 P2-1 - the same defect AI1 P2-4
        // fixed in upload_tile, not synced to this arm), and the dump runs
        // at WM_CLOSE, exactly when the stats line is about to be read.
        let read = self.dump_readback(cw, ch);
        self.ledger.note_inflight(0);
        read
    }

    /// The dump's one draw pass with its error mapping (the DrawFailure
    /// sum → the automation channel's diagnosis string).
    fn dump_draw_pass(&mut self, bg: [u8; 3], plan: Option<&DrawPlan>) -> Result<(), String> {
        self.draw_pass(bg, plan).map_err(|e| match e {
            DrawFailure::Renderer(e) => format!("dump EndDraw failed: {e}"),
            DrawFailure::Effect(e) => format!("dump effect pass failed: {e}"),
            DrawFailure::EffectNotBuilt => {
                format!(
                    "dump effect build failed: {}",
                    self.display
                        .failure
                        .clone()
                        .map_or_else(|| "unrecorded".to_string(), |(_, d)| d)
                )
            }
        })
    }

    /// The dump's readback tail: staging bitmap, copy, map, rows, unmap,
    /// the decode. The FACE decides the staging format and the decode:
    /// the legacy arm is the BGRA8→RGBA8 swap (the pre-#156 bytes,
    /// verbatim); the AC arm maps the FP16 staging and collects the raw
    /// LE u16 RGBA quadruples row by row (P-B's draw_and_read form). Every
    /// `?` here is a caller-side in-flight reset away from leaking the
    /// accounting (see `dump`).
    fn dump_readback(&mut self, cw: u32, ch: u32) -> Result<DumpPixels, String> {
        let face = self.face;
        let (format, row_u16) = match face {
            OutputSurface::Legacy => (face_format(face), 0usize),
            OutputSurface::AcScRgb => (face_format(face), cw as usize * 4),
        };
        // SAFETY: the context is live; the properties struct outlives the
        // call; the bitmap is created bare (never set as the target).
        let readback = unsafe {
            self.context.CreateBitmap(
                D2D_SIZE_U {
                    width: cw,
                    height: ch,
                },
                None,
                0,
                &bitmap_properties_for(
                    format,
                    D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                ),
            )
        }
        .map_err(|e| format!("dump readback CreateBitmap failed: {e}"))?;
        // The context upcasts to its render-target base (the copy SOURCE);
        // the readback bitmap is the destination (cast is a safe QI in
        // windows-core 0.62 — no SAFETY label needed, external review AI2).
        let rt: ID2D1RenderTarget = self
            .context
            .cast()
            .map_err(|e| format!("dump cast to ID2D1RenderTarget failed: {e}"))?;
        let src_rect = D2D_RECT_U {
            left: 0,
            top: 0,
            right: cw,
            bottom: ch,
        };
        // SAFETY: dest point None = (0,0); the source rect covers the whole
        // target (size-validated above); both objects are live.
        unsafe { readback.CopyFromRenderTarget(None, &rt, Some(&src_rect)) }
            .map_err(|e| format!("dump CopyFromRenderTarget failed: {e}"))?;
        // SAFETY: a READ map on a CPU_READ bitmap is the documented access;
        // the mapping is released by the Unmap below before anything drops.
        let mapped = unsafe { readback.Map(D2D1_MAP_OPTIONS_READ) }
            .map_err(|e| format!("dump Map failed: {e}"))?;
        let pitch = mapped.pitch as usize;
        // The legacy arm reads 4-byte rows (BGRA8), the AC arm 8-byte rows
        // (the half quadruple) — one shared guard over the row's byte width.
        let row_bytes = if row_u16 > 0 {
            row_u16 * 2
        } else {
            cw as usize * 4
        };
        if mapped.bits.is_null() || pitch < row_bytes {
            let mapped_pitch = mapped.pitch;
            // Unmap before failing: the mapping must not outlive the call
            // chain even on the error path.
            // SAFETY: paired with the Map above; nothing reads the bits.
            let _ = unsafe { readback.Unmap() };
            return Err(format!(
                "dump Map gave pitch {mapped_pitch} for a {row_bytes}-byte row"
            ));
        }
        if face == OutputSurface::AcScRgb {
            // The AC arm: collect the raw halves row by row (RGBA LE u16
            // quads — the P-B draw_and_read shape), then unmap.
            let mut halves = Vec::with_capacity(row_u16 * ch as usize);
            for row in 0..ch as usize {
                // SAFETY: the guards above pinned pitch ≥ row_bytes and a
                // non-null base; the mapped region holds pitch*ch readable
                // bytes for the lifetime of the map, and the u16 rows stay
                // inside it (row_bytes = row_u16 * 2).
                let slice = unsafe {
                    let row_ptr = mapped.bits.add(row * pitch) as *const u16;
                    std::slice::from_raw_parts(row_ptr, row_u16)
                };
                halves.extend_from_slice(slice);
            }
            // SAFETY: paired with Map above; nothing reads the mapped bits
            // after this point.
            unsafe { readback.Unmap() }.map_err(|e| format!("dump Unmap failed: {e}"))?;
            return Ok(DumpPixels::ScRgbHalves {
                w: cw,
                h: ch,
                halves,
            });
        }
        let mut bgra = vec![0u8; row_bytes * ch as usize];
        for (row, dst_row) in bgra.chunks_mut(row_bytes).enumerate() {
            // SAFETY: the guards above pinned pitch ≥ row_bytes and a
            // non-null base; the mapped region holds pitch*ch readable
            // bytes for the lifetime of the map.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    mapped.bits.add(row * pitch),
                    dst_row.as_mut_ptr(),
                    row_bytes,
                );
            }
        }
        // SAFETY: paired with Map above; nothing reads the mapped bits
        // after this point.
        unsafe { readback.Unmap() }.map_err(|e| format!("dump Unmap failed: {e}"))?;
        let mut rgba = vec![0u8; bgra.len()];
        crate::pixels::bgra_to_rgba(&bgra, &mut rgba);
        Ok(DumpPixels::Rgba8 { w: cw, h: ch, rgba })
    }
}

impl Drop for GpuStack {
    fn drop(&mut self) {
        // Executable teardown order (external review AI2 P2-5: the order
        // used to live only in a comment — any future field inserted with a
        // back-buffer reference would silently break ResizeBuffers' "no
        // buffer references" precondition). Unbind the target first so the
        // CONTEXT's own back-buffer reference is released deterministically,
        // then our two bitmaps (each Releases by its own COM refcount —
        // the uploaded frame bitmap never depended on the context). The
        // remaining fields (context → swapchain → d2d device → dxgi device
        // → factory → d3d device) drop in DECLARATION order, which the
        // language guarantees; they exist so the whole stack dies together
        // (ADR 0002 D8).
        // SAFETY: the context is live; SetTarget(None) is the plain unbind.
        unsafe { self.context.SetTarget(None) };
        self.target = None;
        self.bitmap = None;
        // The device-chain fields are never dereferenced — they exist to
        // HOLD the COM references so the whole stack dies together (ADR
        // 0002 D8); this read is the deliberate keep-alive pin (and keeps
        // dead_code quiet about fields whose only job is existence).
        let _keepalive = (
            &self.d2d_device,
            &self.dxgi_device,
            &self.factory,
            &self.d3d_device,
        );
    }
}

/// Present(0,0) — the interactive/animation posture (no vsync-blocking
/// Present(1), #8's lesson). DXGI_STATUS_OCCLUDED is a SUCCESS code — a
/// benign skip (another window covers us; the next WM_PAINT re-renders,
/// design §13-4: no polling recovery in #80). Loss codes take the ladder;
/// any OTHER failure is deterministic trouble a rebuild cannot fix
/// (`INVALID_CALL` after a bad resize, …) — the old code just logged it
/// and reported Painted, leaving a permanently frozen frame with no
/// recovery path (external review AI2 P1); since #90 it reports
/// [`PaintOutcome::Unrecoverable`], which the caller answers with the
/// deferred fatal (there is no GDI arm to degrade to).
fn present(swapchain: &IDXGISwapChain1) -> PaintOutcome {
    // SAFETY: the shared reference guarantees the swapchain is live; flags
    // 0 = the plain interactive form.
    let hr = unsafe { swapchain.Present(0, DXGI_PRESENT(0)) };
    if is_device_loss(hr) {
        PaintOutcome::DeviceLost
    } else if hr.is_err() {
        eprintln!(
            "riviv: Present returned {:#010x} — unrecoverable renderer error, no fallback renderer left",
            hr.0 as u32
        );
        PaintOutcome::Unrecoverable { hr: hr.0 }
    } else {
        PaintOutcome::Painted
    }
}

// ---------------------------------------------------------------------------
// The WM_PAINT arm (routed from view_proc by window.rs paint_view)
// ---------------------------------------------------------------------------

/// The D2D paint (design §4, ADR 0002 D8 verbatim): IsIconic early-exit →
/// BeginPaint (rcPaint ignored — a flip back buffer is discarded, the
/// whole viewport redraws; a BeginPaint failure is the same system-level
/// fatal upstream's paint path has) → `prepare`
/// (the plan + its uploads) → BeginDraw/Clear/DrawBitmap/EndDraw/Present →
/// EndPaint → the #76 paint handshake (the render stack's health is
/// irrelevant to the decode worker's first-frame wait). Device losses
/// return as [`PaintOutcome::DeviceLost`] for the router's ladder; nothing
/// in here fatals after BeginPaint.
pub(crate) fn paint_d2d(view: HWND, owner: HWND) -> PaintOutcome {
    // SAFETY: read-only query on the live owner.
    if unsafe { IsIconic(owner) }.as_bool() {
        // The skip still must CONSUME the update region (pre-review P2-1):
        // the animation timer keeps invalidating a minimized window, and a
        // WM_PAINT answered without BeginPaint/ValidateRect leaves the
        // region dirty — the queue regenerates WM_PAINT every idle pass and
        // the paint spins hot until restore. Upstream's paint always runs
        // its BeginPaint, which validates implicitly (viv.c:4066 too); this
        // is the equivalent without the draw.
        // SAFETY: validates our own child's whole client area; no borrow is
        // live.
        unsafe {
            let _ = ValidateRect(Some(view), None);
        }
        // The #76 handshake fires here too (pre-review 3-a): the iconic
        // paint still consumes the adoption and releases the worker's held
        // frame — skipping it here would park the decode at the 5 s cap and
        // delay an animation adopted while minimized (not a D2D constraint:
        // "rendered" for the handshake's purpose
        // means "the adoption was consumed by a paint", iconic included).
        // SAFETY: the borrow spans the signal take and notify; nothing
        // pumps.
        if let Some(signal) = unsafe { state_of(owner) }.and_then(|s| s.paint_signal.take()) {
            let (lock, cvar) = &*signal;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        return PaintOutcome::Painted;
    }
    // SAFETY: BeginPaint/EndPaint bracket the whole draw; the state borrow
    // below spans only calls that pump no messages (D2D commands, a mutex
    // notify — the paint-borrow contract, PR #10 P1). The device objects
    // are UI-thread-only (ADR 0002 D8), so no cross-thread hazard exists.
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(view, &mut ps);
        if hdc.is_invalid() {
            // Already inside this function's outer unsafe block. System-
            // level failure (ADR 0001) — and no state borrow is live yet,
            // so the fatal modal cannot alias anything.
            let gle = GetLastError().0;
            fatal(&format!("BeginPaint failed (GLE={gle})"));
        }
        let mut client = RECT::default();
        let _ = GetClientRect(view, &mut client);
        let cw = (client.right - client.left).max(1);
        let ch = (client.bottom - client.top).max(1);
        let Some(state) = state_of(owner) else {
            let _ = EndPaint(view, &ps);
            return PaintOutcome::Painted;
        };
        let bg = if state.fullscreen {
            state.config.fullscreen_bg()
        } else {
            state.config.windowed_bg()
        };
        let frame_gen = state.frame_gen;
        // The master facts before the mutable borrow (Copy values — the
        // shared borrow ends here). The content space rides along (#141):
        // prepare stamps it into every cache key below the master.
        let dims = state.image.as_ref().map(|img| {
            let master = img.surface().master();
            (master.width, master.height, master.content_space)
        });
        // The plan reads the whole state — computed before the mutable gpu
        // borrow (plain data, the borrow ends here).
        let plan = dims.map(|(mw, mh, space)| {
            (
                draw_plan(state, cw, ch, mw as i32, mh as i32),
                mw,
                mh,
                space,
            )
        });
        // #130: the display segment's intent, synced before the mutable
        // gpu borrow (the same computation the dump path runs). #156: the
        // intent is the EXECUTED ARM (the table run through the ratchets
        // and the live face's clamp) plus the profile file, not a bool.
        let (display_arm, display_profile, hdr_white_mscale) = crate::window::display_intent(state);
        let Some(gpu) = state.gpu.as_mut() else {
            // No stack: reachable on the same WM_PAINT whose
            // gpu_rebuild_if_due just deferred a fatal (the router calls
            // through with gpu=None, pre-review 2 F2) and while a fatal
            // modal pumps later paints. The #76 handshake still fires
            // (the iconic arm's rule — the decode must not park at its
            // 5 s cap on a process that is about to exit either way);
            // BeginPaint/EndPaint above validated the region, so no
            // WM_PAINT hot loop.
            if let Some(signal) = state.paint_signal.take() {
                let (lock, cvar) = &*signal;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            }
            let _ = EndPaint(view, &ps);
            return PaintOutcome::Painted;
        };
        // #130: one channel, both draw paths — the intent sync happens
        // before EVERY draw this paint (draw_frame and present_clear
        // alike), so even the blank-letterbox arm stays in the segment.
        gpu.sync_display_intent(display_arm, display_profile.as_deref(), hdr_white_mscale);
        let outcome = match (&plan, state.image.as_ref()) {
            (Some((plan, mw, mh, space)), Some(image)) => {
                // The CPU level source (master + mip cache) — a disjoint
                // field borrow from `gpu`; the window state owns the
                // pixels, the stack only uploads them (#82).
                let mut levels = MasterLevels {
                    master: Some(image.surface().master()),
                    cache: &mut state.levels,
                    frame_gen,
                };
                let diag = crate::gpu::Diagnostics {
                    tile_edge: state.tile_edge,
                };
                match gpu.prepare(frame_gen, (*mw, *mh), *space, plan, diag, &mut levels) {
                    Ok(()) => gpu.draw_frame(plan),
                    Err(e) => {
                        // Upload trouble: blank this frame (the previous
                        // frame must not linger behind a failed adopt).
                        // Consecutive failures ESCALATE (#90, the #82 PR
                        // #91 AI3 handoff): a driver that keeps failing
                        // CreateBitmap without ever reporting device loss
                        // must not blank + retry forever — at
                        // PREPARE_ESCALATION_FAILURES in a row the paint
                        // reports DeviceLost after the blank present, so
                        // the router's ladder rebuilds, escalates to WARP
                        // (its 3-in-10s window) and finally defers the
                        // fatal. The count lives on the stack, so each
                        // ladder rebuild restarts it; the dump path never
                        // escalates (one-shot, no ladder consumer).
                        // Boundary note (pre-review 2 F4): the escalation
                        // advances only under PAINT pressure — a static
                        // unattended image parks at count 1 with a blank
                        // viewport until input/animation repaints (the
                        // pre-#90 shape for a sick driver was the same
                        // blank-and-wait, so no regression; with paints
                        // flowing the whole ladder is bounded at ~18).
                        gpu.prepare_failures += 1;
                        eprintln!("riviv: d2d frame upload failed, blanking this frame: {e}");
                        if prepare_escalates(gpu.prepare_failures) {
                            eprintln!(
                                "riviv: {} consecutive frame upload failures — feeding the device-loss ladder",
                                gpu.prepare_failures
                            );
                            // The blank present's own verdict outranks the
                            // escalation (pre-review 2 F3): an
                            // Unrecoverable EndDraw there is deterministic
                            // trouble and must take its deferred-fatal arm,
                            // not be misreported as device loss for the
                            // ladder to chew on.
                            match gpu.present_clear(bg) {
                                PaintOutcome::Unrecoverable { hr } => {
                                    PaintOutcome::Unrecoverable { hr }
                                }
                                _ => PaintOutcome::DeviceLost,
                            }
                        } else {
                            gpu.present_clear(bg)
                        }
                    }
                }
            }
            _ => gpu.present_clear(bg),
        };
        // The #76 handshake (design §4): fired whether the frame rendered,
        // blanked or degraded — the worker's decode must not stall on the
        // render stack's health (the 5s cap exists for exactly this).
        if let Some(signal) = state.paint_signal.take() {
            let (lock, cvar) = &*signal;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        let _ = EndPaint(view, &ps);
        outcome
    }
}

/// The top-level HWND behind the viewport child (the MakeWindowAssociation
/// and rebuild paths need the OWNER — the flip association counts per
/// top-level window, design §3-4).
pub(crate) fn owner_of(view: HWND) -> HWND {
    // SAFETY: read-only ancestor query on a live child; a failed query
    // degrades to the null handle (the callers guard it).
    unsafe { GetParent(view) }.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct2D::{
        D2D1_INTERPOLATION_MODE_ANISOTROPIC, D2D1_INTERPOLATION_MODE_CUBIC,
        D2D1_INTERPOLATION_MODE_MULTI_SAMPLE_LINEAR,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM_SRGB;

    // ---- failure_window (design §7) ----

    #[test]
    fn the_first_two_failures_inside_the_window_recover_in_place() {
        // One loss: rebuild the same kind, no escalation.
        let mut failures = Vec::new();
        assert_eq!(
            failure_window(1_000, false, &mut failures),
            FailureVerdict::None
        );
        assert_eq!(
            failure_window(2_000, false, &mut failures),
            FailureVerdict::None
        );
        assert_eq!(
            failures,
            vec![1_000, 2_000],
            "both timestamps stay recorded"
        );
    }

    #[test]
    fn the_third_failure_inside_the_window_escalates_and_clears() {
        let mut failures = Vec::new();
        let _ = failure_window(1_000, false, &mut failures);
        let _ = failure_window(2_000, false, &mut failures);
        assert_eq!(
            failure_window(3_000, false, &mut failures),
            FailureVerdict::Escalate,
            "3-in-10s switches to WARP"
        );
        assert!(failures.is_empty(), "the escalation starts a fresh count");
    }

    #[test]
    fn an_escalated_warp_stack_that_fails_again_is_fatal() {
        let mut failures = Vec::new();
        let _ = failure_window(1_000, true, &mut failures);
        let _ = failure_window(2_000, true, &mut failures);
        assert_eq!(
            failure_window(3_000, true, &mut failures),
            FailureVerdict::Fatal,
            "WARP is the permanent fallback; failing it repeatedly is the end"
        );
    }

    #[test]
    fn timestamps_outside_the_window_are_pruned() {
        // 9_999 ms after a failure it still counts; at 10_000 it pruned —
        // so 3 failures spread 6s apart never accumulate to an escalation.
        let mut failures = Vec::new();
        let _ = failure_window(0, false, &mut failures);
        assert_eq!(
            failure_window(10_000, false, &mut failures),
            FailureVerdict::None,
            "the t=0 entry is exactly one step past the window"
        );
        assert_eq!(failures, vec![10_000]);
        // The wrapping compare (GetTickCount wraps at 2^32 ms).
        let mut failures = vec![u32::MAX - 100];
        assert_eq!(
            failure_window(300, false, &mut failures),
            FailureVerdict::None,
            "a pre-wrap timestamp is 400ms old across the wrap"
        );
        assert_eq!(failures, vec![u32::MAX - 100, 300]);
    }

    // ---- prepare_escalates (the #90 consecutive-upload-failure gate) ----

    #[test]
    fn a_lone_prepare_failure_keeps_the_frame_blanked() {
        // One transient upload failure: keep the stack, blank this frame
        // (the present still runs — only the gate stays closed).
        assert!(!prepare_escalates(0));
        assert!(!prepare_escalates(1));
    }

    #[test]
    fn two_consecutive_prepare_failures_stay_below_the_escalation() {
        // The threshold is inclusive at three: two blanks still retry in
        // place (a driver hiccup spans a frame or two without tearing the
        // stack down).
        assert!(!prepare_escalates(2));
    }

    #[test]
    fn the_third_consecutive_prepare_failure_escalates_into_the_ladder() {
        // #90 / #82 PR #91 AI3: three in a row report DeviceLost — the
        // router's ladder rebuilds (same kind), and its existing 3-in-10s
        // window escalates to WARP and finally defers the fatal, so a
        // persistently failing CreateBitmap is bounded, not infinite.
        assert!(prepare_escalates(3));
        assert!(prepare_escalates(10));
        // The threshold constant itself is the contract the smoke greps.
        assert_eq!(PREPARE_ESCALATION_FAILURES, 3);
    }

    #[test]
    fn prepare_escalation_only_opens_at_the_threshold_not_before() {
        // The gate only ever feeds the LADDER (which owns the WARP switch
        // and the fatal); it has no opinion about the stack kind, and
        // every count below the threshold stays closed.
        for n in 0..PREPARE_ESCALATION_FAILURES {
            assert!(!prepare_escalates(n));
        }
    }

    // ---- d2d_interp_mode (#81's full filter table) ----

    #[test]
    fn the_one_to_one_predicate_requires_both_axes_to_match_the_source() {
        // L0's core predicate (pre-review P3-3: pinned directly, not just
        // end-to-end through the smoke): both axes must equal the source —
        // a match on one axis alone is still a filtered render.
        assert!(one_to_one_render(300, 200, 300, 200));
        assert!(!one_to_one_render(300, 201, 300, 200));
        assert!(!one_to_one_render(301, 200, 300, 200));
        assert!(!one_to_one_render(150, 100, 300, 200));
    }

    #[test]
    fn one_to_one_is_always_nearest() {
        // The pixel-exact contract outranks every config value.
        assert_eq!(
            d2d_interp_mode(true, true, true, false),
            D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR
        );
        assert_eq!(
            d2d_interp_mode(true, false, false, true),
            D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR
        );
    }

    #[test]
    fn shrinking_follows_shrink_blit_mode() {
        assert_eq!(
            d2d_interp_mode(false, true, false, true),
            D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
            "shrink_blit_mode=1 (HALFTONE) draws high-quality cubic — \
             the #81/ADR 0002 D6 upgrade over GDI HALFTONE"
        );
        assert_eq!(
            d2d_interp_mode(false, false, false, true),
            D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
            "shrink_blit_mode=0 draws nearest"
        );
    }

    #[test]
    fn magnifying_follows_mag_filter() {
        assert_eq!(
            d2d_interp_mode(false, false, true, false),
            D2D1_INTERPOLATION_MODE_LINEAR,
            "mag_filter=1 (HALFTONE) draws linear"
        );
        assert_eq!(
            d2d_interp_mode(false, false, false, false),
            D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
            "mag_filter=0 (COLORONCOLOR) draws nearest"
        );
    }

    #[test]
    fn the_draw_bitmap_mode_enum_pins_the_six_d2d1_1_h_values() {
        // The full D2D1_INTERPOLATION_MODE table the DrawBitmap signature
        // takes, value-pinned against d2d1_1.h so a windows-rs
        // regeneration or a wrong-tier constant in the #81 filter table
        // fails loudly instead of shipping a silently different kernel.
        assert_eq!(D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR.0 as u32, 0);
        assert_eq!(D2D1_INTERPOLATION_MODE_LINEAR.0 as u32, 1);
        assert_eq!(D2D1_INTERPOLATION_MODE_CUBIC.0 as u32, 2);
        assert_eq!(D2D1_INTERPOLATION_MODE_MULTI_SAMPLE_LINEAR.0 as u32, 3);
        assert_eq!(D2D1_INTERPOLATION_MODE_ANISOTROPIC.0 as u32, 4);
        assert_eq!(
            D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC.0 as u32, 5,
            "the shrink Linear tier's kernel"
        );
    }

    // ---- the giant path's device bound (design §5, #82) ----
    //
    // #80's gate (a frame past `GetMaximumBitmapSize` tears the stack down
    // and renders through GDI) is GONE: the D2D arm draws giants itself,
    // as a level bitmap or as tiles. The device bound is now a plan input
    // — `tile::plan_frame`'s `max_bitmap` argument — and its behavior is
    // pinned by tile.rs's level tests (a level at/past the max tiles, one
    // under it is a single bitmap). What remains worth pinning here is the
    // budget the stack derives from it:

    #[test]
    fn the_stack_cap_comes_from_the_driver_budget_with_our_own_ceiling() {
        use crate::tile::{SELF_CAP_BYTES, budget_cap};
        // The stack stores whatever `budget_cap` decided; a huge driver
        // budget must not become an unbounded tile cache, and a tiny one
        // must not starve the viewport.
        assert_eq!(budget_cap(None), SELF_CAP_BYTES);
        assert_eq!(budget_cap(Some(u64::MAX)), SELF_CAP_BYTES);
        assert!(budget_cap(Some(0)) >= crate::tile::MIN_CAP_BYTES);
    }

    // ---- the background color roundtrip (design §4's byte-exact argument) ----

    #[test]
    fn every_background_byte_round_trips_through_the_unorm_pipeline() {
        // u8 → f32(v/255) → UNORM write round(v*255): the mantissa argument
        // in design §4 says this is exact for ALL 256 values — pin it.
        for v in 0u32..=255 {
            let color = bg_color_f([v as u8, 0, 0]);
            assert_eq!((color.r * 255.0).round() as u32, v, "r channel {v}");
            let color = bg_color_f([0, v as u8, 0]);
            assert_eq!((color.g * 255.0).round() as u32, v, "g channel {v}");
            let color = bg_color_f([0, 0, v as u8]);
            assert_eq!((color.b * 255.0).round() as u32, v, "b channel {v}");
        }
        // Alpha is forced opaque: the letterbox writes 255.
        assert_eq!(bg_color_f([0, 0, 0]).a, 1.0);
    }

    #[test]
    fn the_ac_face_letterbox_is_the_srgb_decoded_linear_value_per_channel() {
        // P-C's two-sided contract, as a 256-value pin: the AC face's
        // direct Clear must write the sRGB-DECODED (linear) value — the
        // DWM re-encodes with the exact OETF, so only the decoded value
        // lands back on the same byte; the legacy arm stays the code
        // value (bg_color_f itself, unchanged).
        for v in 0u32..=255 {
            let byte = v as u8;
            let ac = bg_color_f_for_face([byte, 0, 0], OutputSurface::AcScRgb);
            assert_eq!(
                ac.r,
                crate::pixels::srgb_decode(f32::from(byte) / 255.0),
                "ac r channel {v}"
            );
            let ac_g = bg_color_f_for_face([0, byte, 0], OutputSurface::AcScRgb);
            assert_eq!(
                ac_g.g,
                crate::pixels::srgb_decode(f32::from(byte) / 255.0),
                "ac g channel {v}"
            );
            let ac_b = bg_color_f_for_face([0, 0, byte], OutputSurface::AcScRgb);
            assert_eq!(
                ac_b.b,
                crate::pixels::srgb_decode(f32::from(byte) / 255.0),
                "ac b channel {v}"
            );
            // The legacy arm IS the pre-#156 value, byte for byte.
            let legacy = bg_color_f_for_face([byte, 0, 0], OutputSurface::Legacy);
            assert_eq!(legacy, bg_color_f([byte, 0, 0]), "legacy arm {v}");
            assert_eq!(legacy.r, f32::from(byte) / 255.0);
        }
        // Alpha is forced opaque on both faces.
        assert_eq!(
            bg_color_f_for_face([0, 0, 0], OutputSurface::AcScRgb).a,
            1.0
        );
    }

    // ---- backend labels (§8's evidence channel) ----

    #[test]
    fn backend_labels_distinguish_hardware_from_warp() {
        assert_eq!(backend_label(true), "d2d/hw");
        assert_eq!(backend_label(false), "d2d/warp");
    }

    // ---- the upload key (#141, ADR 0003 D1) ----

    #[test]
    fn the_base_bitmap_reuploads_when_the_generation_or_the_space_moves() {
        // The residency comparison `ensure_base` runs: the same key hits
        // (no re-upload), and a change in EITHER the frame generation or
        // the content space misses — a same-session 8-bit/FP16 pair's
        // bitmaps can never stand in for each other. The level and
        // dimension terms were the pre-#141 quartet and keep their roles.
        let base = UploadKey::new(7, ContentSpace::Srgb, 0, 1920, 1080);
        assert_eq!(base, UploadKey::new(7, ContentSpace::Srgb, 0, 1920, 1080));
        assert_ne!(
            base,
            UploadKey::new(8, ContentSpace::Srgb, 0, 1920, 1080),
            "a new generation re-uploads"
        );
        assert_ne!(
            base,
            UploadKey::new(7, ContentSpace::F16Srgb, 0, 1920, 1080),
            "a content-space change re-uploads"
        );
        assert_ne!(
            base,
            UploadKey::new(7, ContentSpace::Srgb, 1, 1920, 1080),
            "a new level re-uploads"
        );
        assert_ne!(
            base,
            UploadKey::new(7, ContentSpace::Srgb, 0, 960, 540),
            "new dimensions re-upload"
        );
    }

    // ---- the upload formats (#143, ADR 0003 D3/D6) ----

    #[test]
    fn the_swapchain_formats_are_pinned_per_output_face() {
        // ADR 0003 D3's legacy freeze + ADR 0004 D3's dual arms, pinned as
        // values: the LEGACY face's swapchain (and every surface drawn
        // INTO it) stays B8G8R8A8_UNORM — the _SRGB variant would
        // linearize the bytes — and the AC face's is R16G16B16A16_FLOAT,
        // the FP16 scRGB declaration container. Two faces, two formats,
        // both never the _SRGB variant.
        assert_eq!(SWAPCHAIN_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM);
        assert_ne!(
            SWAPCHAIN_FORMAT.0, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB.0,
            "UNORM (87) and _SRGB (91) are different formats — the freeze means the UNORM one"
        );
        assert_eq!(AC_SWAPCHAIN_FORMAT, DXGI_FORMAT_R16G16B16A16_FLOAT);
        // The dispatch: face_format is the one place both arms come from.
        assert_eq!(face_format(OutputSurface::Legacy), SWAPCHAIN_FORMAT);
        assert_eq!(face_format(OutputSurface::AcScRgb), AC_SWAPCHAIN_FORMAT);
        assert_ne!(
            face_format(OutputSurface::Legacy),
            face_format(OutputSurface::AcScRgb),
            "the arms are distinct formats — a same-format pair would hide a face mixup"
        );
    }

    #[test]
    fn the_sharpen_property_indices_match_the_sdk_header() {
        // d2d1effects_2.h:271-285, the #130 transcribe-from-the-header
        // precedent (the docs effect page is a stub): SHARPNESS is index
        // 0, THRESHOLD is index 1 — pinned so a transcription slip cannot
        // silently move a SetValue onto the wrong property (ADR 0006 D6).
        assert_eq!(D2D1_SHARPEN_PROP_SHARPNESS, 0);
        assert_eq!(D2D1_SHARPEN_PROP_THRESHOLD, 1);
        assert_ne!(D2D1_SHARPEN_PROP_SHARPNESS, D2D1_SHARPEN_PROP_THRESHOLD);
    }

    /// #191's property indices carry a STRONGER pin than sharpen's: the
    /// windows 0.62.2 crate binds this enum natively, so the transcribed
    /// constants are checked against the crate's own export — two
    /// independent sources (the header transcription and the crate's
    /// metadata) must agree.
    #[test]
    fn the_white_balance_property_indices_match_the_crate_export() {
        use windows::Win32::Graphics::Direct2D as d2d;
        assert_eq!(
            D2D1_TEMPERATUREANDTINT_PROP_TEMPERATURE,
            d2d::D2D1_TEMPERATUREANDTINT_PROP_TEMPERATURE.0 as u32
        );
        assert_eq!(
            D2D1_TEMPERATUREANDTINT_PROP_TINT,
            d2d::D2D1_TEMPERATUREANDTINT_PROP_TINT.0 as u32
        );
        assert_ne!(
            D2D1_TEMPERATUREANDTINT_PROP_TEMPERATURE,
            D2D1_TEMPERATUREANDTINT_PROP_TINT
        );
    }

    /// #193's pins are the strongest of the three knives: windows 0.62.2
    /// binds the Contrast CLSID AND its property enum natively, so both
    /// sides are checked against independent sources — the property
    /// indices against the crate's own enum export, the CLSID against
    /// the SDK header's DEFINE_GUID (d2d1effects_2.h:26, hand-read —
    /// the crate's metadata cannot be asked for its source line).
    #[test]
    fn the_contrast_property_indices_match_the_crate_export() {
        use windows::Win32::Graphics::Direct2D as d2d;
        assert_eq!(
            D2D1_CONTRAST_PROP_CONTRAST,
            d2d::D2D1_CONTRAST_PROP_CONTRAST.0 as u32
        );
        assert_eq!(
            D2D1_CONTRAST_PROP_CLAMP_INPUT,
            d2d::D2D1_CONTRAST_PROP_CLAMP_INPUT.0 as u32
        );
        assert_ne!(D2D1_CONTRAST_PROP_CONTRAST, D2D1_CONTRAST_PROP_CLAMP_INPUT);
        // d2d1effects_2.h:26 — DEFINE_GUID(CLSID_D2D1Contrast,
        // 0xb648a78a, 0x0ed5, 0x4f80, 0xa9, 0x4a, 0x8e, 0x82, 0x5a,
        // 0xca, 0x6b, 0x77).
        assert_eq!(
            d2d::CLSID_D2D1Contrast,
            GUID::from_u128(0xb648a78a_0ed5_4f80_a94a_8e825aca6b77)
        );
    }

    /// #193: the config's −10..=10 integer scale maps onto the docs
    /// enum page's −1.0..1.0 CONTRAST domain exactly — the same exact-
    /// arithmetic shape as the white-balance scale (0.1 per step, no
    /// rounding drift: /10.0 of small ints is exact in f32).
    #[test]
    fn the_contrast_scale_spans_the_docs_domain_exactly() {
        assert_eq!(f32::from(-10i8) / 10.0, -1.0);
        assert_eq!(f32::from(10i8) / 10.0, 1.0);
        assert_eq!(f32::from(0i8) / 10.0, 0.0);
        let stepped: Vec<f32> = (-10..=10i8).map(|v| f32::from(v) / 10.0).collect();
        for (i, w) in stepped.windows(2).enumerate() {
            let (a, b) = (w[0], w[1]);
            assert!(b > a, "step {i} does not advance ({a} -> {b})");
        }
    }

    /// #191: the config's −10..=10 integer scale maps onto the docs
    /// enum page's −1.0..1.0 TEMPERATURE domain exactly — both edges,
    /// zero, and a signed middle step (0.1 per step, no rounding drift:
    /// /10.0 of small ints is exact in f32).
    #[test]
    fn the_white_balance_scale_spans_the_docs_domain_exactly() {
        assert_eq!(f32::from(-10i8) / 10.0, -1.0);
        assert_eq!(f32::from(10i8) / 10.0, 1.0);
        assert_eq!(f32::from(0i8) / 10.0, 0.0);
        assert_eq!(f32::from(-7i8) / 10.0, -0.7);
        assert_eq!(f32::from(3i8) / 10.0, 0.3);
        // every int step is representable — the whole combo walks the
        // domain without a single colliding float.
        let stepped: Vec<f32> = (-10..=10i8).map(|v| f32::from(v) / 10.0).collect();
        for (i, w) in stepped.windows(2).enumerate() {
            let (a, b) = (w[0], w[1]);
            assert!(b > a, "step {i} does not advance ({a} -> {b})");
        }
    }

    #[test]
    fn the_upload_format_dispatches_by_content_space() {
        // The D3 shape in one table: the Srgb arm keeps the 8-bit era's
        // BGRA8 bitmap byte-for-byte, the F16Srgb arm uploads the halves
        // into an R16G16B16A16_FLOAT bitmap — an INPUT surface format, so
        // it must differ from the frozen SWAPCHAIN_FORMAT.
        assert_eq!(
            upload_format(ContentSpace::Srgb),
            DXGI_FORMAT_B8G8R8A8_UNORM
        );
        assert_eq!(
            upload_format(ContentSpace::Srgb),
            SWAPCHAIN_FORMAT,
            "the 8-bit arm is bit-identical to the pre-#143 upload"
        );
        assert_eq!(
            upload_format(ContentSpace::F16Srgb),
            DXGI_FORMAT_R16G16B16A16_FLOAT
        );
        assert_ne!(
            upload_format(ContentSpace::F16Srgb),
            SWAPCHAIN_FORMAT,
            "f16 lives in input surfaces; the output face stays BGRA8 UNORM"
        );
        // #154 (ADR 0004 D2): the wide container rides the f16 arm —
        // the same halves layout, the same zero-conversion upload; the
        // swapchain's own arms stay frozen until #156.
        assert_eq!(
            upload_format(ContentSpace::F16P3),
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            "F16P3 shares the f16 halves layout byte for byte"
        );
    }

    #[test]
    fn the_upload_bpp_matches_the_format_layout() {
        // The pitch math's inputs: BGRA8 is 4 bytes per pixel, the RGBA
        // half quadruple is 8 — the same numbers the CPU master's own
        // storage (pixels.rs) and the level cache (#142) already use.
        assert_eq!(upload_bpp(ContentSpace::Srgb), 4);
        assert_eq!(upload_bpp(ContentSpace::F16Srgb), 8);
        // #154 (ADR 0004 D2): the wide container pays the same 8 B/px —
        // every #144 budget derivation holds unchanged.
        assert_eq!(upload_bpp(ContentSpace::F16P3), 8);
    }

    #[test]
    fn the_shared_loss_table_separates_rebuildable_from_deterministic() {
        // External review AI2 P1: the loss codes (ladder — a same-spec
        // rebuild can plausibly fix them) vs everything else (the
        // deterministic errors the ladder cannot fix — since #90 they
        // land in the deferred fatal instead of a session degrade).
        for hr in [
            DXGI_ERROR_DEVICE_REMOVED,
            DXGI_ERROR_DEVICE_RESET,
            DXGI_ERROR_DRIVER_INTERNAL_ERROR,
            D2DERR_RECREATE_TARGET,
        ] {
            assert!(is_device_loss(hr), "{:#010x} is a loss code", hr.0 as u32);
        }
        // E_INVALIDARG / D2DERR_NOT_SUPPORTED style failures: NOT loss.
        for hr in [
            windows::core::HRESULT(0x8007_0057_u32 as _), // E_INVALIDARG
            windows::core::HRESULT(0x8899_0001_u32 as _), // D2DERR_NOT_SUPPORTED-ish
        ] {
            assert!(
                !is_device_loss(hr),
                "{:#010x} is not a loss code",
                hr.0 as u32
            );
        }
    }

    /// The A4 negative-control probe (#187, ADR 0006 D6): pins the LIVE
    /// runtime's own sharpen-property behavior instead of trusting the
    /// docs enum page — defaults read back 0.0 and out-of-domain writes
    /// are refused without changing the value. Effect-object creation
    /// needs no hardware, so a WARP device context carries the probe.
    /// Ignored: an instrument touching the live D2D runtime (the smoke
    /// drives it via `cargo test -- --ignored`), not pure logic.
    #[test]
    #[ignore = "smoke #187 A4 probe: pins the live D2D sharpen defaults"]
    fn smoke187_sharpen_property_domain_probe() {
        let d3d = create_d3d_device(true).expect("a WARP D3D device always exists");
        let dxgi_device: IDXGIDevice = d3d.cast().expect("QI IDXGIDevice");
        // SAFETY: process-wide factory creation taking only the enum +
        // options None; the result is checked.
        let factory: ID2D1Factory1 =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                .expect("D2D1CreateFactory");
        // SAFETY: both operands are live; the result is checked.
        let d2d_device = unsafe { factory.CreateDevice(&dxgi_device) }.expect("D2D CreateDevice");
        // SAFETY: the device is live; the options enum is a plain value.
        let context: ID2D1DeviceContext =
            unsafe { d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE) }
                .expect("CreateDeviceContext");
        // SAFETY: the context is live; the CLSID is a static constant.
        let sharpen = unsafe { context.CreateEffect(&CLSID_D2D1Sharpen) }
            .expect("CreateEffect(Sharpen) on WARP");
        fn read_f32(effect: &ID2D1Effect, index: u32) -> f32 {
            let mut buf = [0u8; 4];
            // SAFETY: read-only property query on the live effect; FLOAT
            // properties read 4 bytes; the buffer outlives the call.
            unsafe { effect.GetValue(index, D2D1_PROPERTY_TYPE_FLOAT, &mut buf) }
                .unwrap_or_else(|e| panic!("GetValue({index}) failed: {e}"));
            f32::from_ne_bytes(buf)
        }
        fn write_f32(effect: &ID2D1Effect, index: u32, value: f32) -> windows::core::Result<()> {
            // SAFETY: property write on the live effect; a FLOAT writes
            // 4 bytes; the value outlives the call.
            unsafe { effect.SetValue(index, D2D1_PROPERTY_TYPE_FLOAT, &value.to_ne_bytes()) }
        }
        // The defaults the docs enum page promises (SHARPNESS/THRESHOLD
        // both 0.0): read back from the real effect object.
        assert_eq!(
            read_f32(&sharpen, D2D1_SHARPEN_PROP_SHARPNESS),
            0.0,
            "SHARPNESS default reads back 0.0"
        );
        assert_eq!(
            read_f32(&sharpen, D2D1_SHARPEN_PROP_THRESHOLD),
            0.0,
            "THRESHOLD default reads back 0.0"
        );
        // In-domain boundary writes succeed (the page's 0.0..=10.0 and
        // 0.0..=1.0 are CLOSED domains per the config int scale 0..=10).
        for value in [0.0f32, 10.0] {
            write_f32(&sharpen, D2D1_SHARPEN_PROP_SHARPNESS, value)
                .unwrap_or_else(|e| panic!("in-domain SHARPNESS {value} refused: {e}"));
        }
        // What the runtime ACTUALLY does with out-of-domain FLOAT writes
        // (probed 2026-10-01, pinned here — the pre-probe assumption that
        // D2D refuses them was wrong): NOTHING is refused. SHARPNESS
        // clamps into the documented domain on both sides; THRESHOLD
        // stores an over-domain write VERBATIM (1.5 reads back 1.5 — the
        // upper bound is not enforced) while the negative side clamps to
        // 0.0. Each step departs from a distinguishable prior value (a
        // "left unchanged" outcome can never alias the clamped one):
        // re-seed SHARPNESS to 5.0 first, so -0.5 reading back 0.0 (not
        // 5.0) proves the write took effect, then 10.5/100.0 reading
        // back 10.0 (not 0.0) prove the clamp. This is WHY riviv never
        // relies on platform-side enforcement: the config int key
        // 0..=10 (ADR 0006 D6) is the ONLY gate, and THRESHOLD is the
        // pinned in-code constant 0.0.
        write_f32(&sharpen, D2D1_SHARPEN_PROP_SHARPNESS, 5.0)
            .unwrap_or_else(|e| panic!("mid-domain SHARPNESS re-seed refused: {e}"));
        write_f32(&sharpen, D2D1_SHARPEN_PROP_SHARPNESS, -0.5)
            .unwrap_or_else(|e| panic!("out-of-domain write unexpectedly refused: {e}"));
        assert_eq!(
            read_f32(&sharpen, D2D1_SHARPEN_PROP_SHARPNESS),
            0.0,
            "SHARPNESS -0.5 clamps to the domain floor (5.0 was the prior value)"
        );
        write_f32(&sharpen, D2D1_SHARPEN_PROP_SHARPNESS, 10.5)
            .unwrap_or_else(|e| panic!("out-of-domain write unexpectedly refused: {e}"));
        assert_eq!(
            read_f32(&sharpen, D2D1_SHARPEN_PROP_SHARPNESS),
            10.0,
            "SHARPNESS 10.5 clamps to the domain ceiling (0.0 was the prior value)"
        );
        write_f32(&sharpen, D2D1_SHARPEN_PROP_SHARPNESS, 100.0)
            .unwrap_or_else(|e| panic!("out-of-domain write unexpectedly refused: {e}"));
        assert_eq!(
            read_f32(&sharpen, D2D1_SHARPEN_PROP_SHARPNESS),
            10.0,
            "SHARPNESS 100.0 clamps to the domain ceiling"
        );
        write_f32(&sharpen, D2D1_SHARPEN_PROP_THRESHOLD, 1.5)
            .unwrap_or_else(|e| panic!("out-of-domain write unexpectedly refused: {e}"));
        assert_eq!(
            read_f32(&sharpen, D2D1_SHARPEN_PROP_THRESHOLD),
            1.5,
            "THRESHOLD 1.5 is stored VERBATIM (the platform does not enforce the ceiling)"
        );
        write_f32(&sharpen, D2D1_SHARPEN_PROP_THRESHOLD, -0.1)
            .unwrap_or_else(|e| panic!("out-of-domain write unexpectedly refused: {e}"));
        assert_eq!(
            read_f32(&sharpen, D2D1_SHARPEN_PROP_THRESHOLD),
            0.0,
            "THRESHOLD -0.1 clamps to the floor (1.5 was the prior value)"
        );
    }

    #[test]
    fn hdr_white_scale_matrix_scales_rgb_only_leaves_alpha_unscaled_and_rejects_invalid_levels() {
        // Valid OS SDR white levels (80, 124, 220, 300 nit) -> exact linear scRGB scale.
        assert_eq!(hdr_sdr_white_scale_from_mscale(1000), Some(1.0));
        assert_eq!(hdr_sdr_white_scale_from_mscale(1550), Some(1.55));
        assert_eq!(hdr_sdr_white_scale_from_mscale(2750), Some(2.75));
        assert_eq!(hdr_sdr_white_scale_from_mscale(3750), Some(3.75));
        // Zero / below-80-nit / absurd white levels are rejected.
        assert_eq!(hdr_sdr_white_scale_from_mscale(0), None);
        assert_eq!(hdr_sdr_white_scale_from_mscale(999), None);
        assert_eq!(hdr_sdr_white_scale_from_mscale(20_001), None);

        // Matrix evaluation `[R G B A 1] * M` across 80 nit (1.0x), 220 nit (2.75x),
        // and 300 nit (3.75x): RGB scales linearly (preserving >1.0 highlights & <0.0
        // wide gamut), alpha is NEVER scaled (tested for 0.0, 0.5, 1.0).
        let apply = |m: &[f32; 20], rgba: [f32; 4]| -> [f32; 4] {
            let mut out = [0.0f32; 4];
            for col in 0..4 {
                out[col] = rgba[0] * m[col]
                    + rgba[1] * m[4 + col]
                    + rgba[2] * m[8 + col]
                    + rgba[3] * m[12 + col]
                    + m[16 + col];
            }
            out
        };
        for &scale in &[1.0f32, 2.75, 3.75] {
            let m = hdr_white_scale_matrix_5x4(scale);
            // Neutral SDR white (1,1,1,1) -> (scale, scale, scale, 1.0)
            assert_eq!(apply(&m, [1.0, 1.0, 1.0, 1.0]), [scale, scale, scale, 1.0]);
            // HDR highlight + wide-gamut negative channel + partial alpha 0.5
            let res = apply(&m, [2.8716, 0.5, -0.058, 0.5]);
            assert!((res[0] - 2.8716 * scale).abs() < 1e-4);
            assert!((res[1] - 0.5 * scale).abs() < 1e-5);
            assert!((res[2] - (-0.058) * scale).abs() < 1e-5);
            assert_eq!(res[3], 0.5, "alpha must never be scaled by white level");
            assert_eq!(apply(&m, [0.0, 0.0, 0.0, 0.0])[3], 0.0);
        }

        // Phase-1 intermediate clear color: ScRgbDirect uses linear srgb_decode
        // (scaled once in Phase 2 to match OS SDR white), whereas all ColorManagement
        // arms keep gamma code values verbatim.
        let mid = [128u8, 128, 128];
        let hdr_clear = intermediate_clear_color(mid, DisplayArm::ScRgbDirect);
        let lin_mid = crate::pixels::srgb_decode(128.0 / 255.0);
        assert!((hdr_clear.r - lin_mid).abs() < 1e-6);
        assert_eq!(hdr_clear.a, 1.0);
        let white_hdr = intermediate_clear_color([255, 255, 255], DisplayArm::ScRgbDirect);
        assert_eq!(
            (white_hdr.r, white_hdr.g, white_hdr.b, white_hdr.a),
            (1.0, 1.0, 1.0, 1.0)
        );
        for arm in [
            DisplayArm::Direct,
            DisplayArm::SrgbToDisplay,
            DisplayArm::P3ToSrgb,
            DisplayArm::P3ToDisplay,
            DisplayArm::P3ToScRgb,
        ] {
            assert_eq!(intermediate_clear_color(mid, arm), bg_color_f(mid));
        }

        // Direct Clear scaling on AcScRgb under HDR active (220 nit -> 2.75x) vs
        // ACM-SDR (mscale=0 -> 1.0x) vs Legacy face (always unscaled code values).
        let ac_hdr_white =
            bg_color_f_for_face_scaled([255, 255, 255], OutputSurface::AcScRgb, 2750);
        assert_eq!(
            (
                ac_hdr_white.r,
                ac_hdr_white.g,
                ac_hdr_white.b,
                ac_hdr_white.a
            ),
            (2.75, 2.75, 2.75, 1.0)
        );
        let ac_acm_white = bg_color_f_for_face_scaled([255, 255, 255], OutputSurface::AcScRgb, 0);
        assert_eq!(
            (
                ac_acm_white.r,
                ac_acm_white.g,
                ac_acm_white.b,
                ac_acm_white.a
            ),
            (1.0, 1.0, 1.0, 1.0)
        );
        let legacy_white = bg_color_f_for_face_scaled([255, 255, 255], OutputSurface::Legacy, 2750);
        assert_eq!(legacy_white, bg_color_f([255, 255, 255]));
    }

    /// Same-process real-GPU + real-acceptance-photo hot-transition verification
    /// for `activeColorMode=HDR`, `SDRWhiteLevel=2750 (220 nit)`, and dynamic
    /// laptop peak `211.2 -> 942.857 -> 211.2 -> 942.857` (test-only injected
    /// DXGI peak, zero OS setting modifications, zero production switches):
    /// `RIVIV_HEIC_HDR_SAMPLE=<path> cargo test --release hdr_peak_hot_transition_211_943_211_real_gpu -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn hdr_peak_hot_transition_211_943_211_real_gpu() {
        use std::sync::atomic::AtomicBool;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
        };
        use windows::core::PCWSTR;

        use crate::display_profile::{DxgiHdrOutput, compute_hdr_cap, freshness_changed_with_hdr};
        use crate::loader::{DecodeEnv, LoadReply};
        use crate::transform_stage::{AcState, DisplayProfileQuery, DisplayProfileSpace};
        use crate::window::{
            HdrRederiveAction, HdrRederiveInput, hdr_decode_inputs_changed, plan_hdr_rederive,
            resolve_display_intent_for_hdr,
        };

        let sample_path =
            std::env::var("RIVIV_HEIC_HDR_SAMPLE").expect("RIVIV_HEIC_HDR_SAMPLE must be set");
        let bytes = std::fs::read(&sample_path).expect("read HDR sample");
        let term = AtomicBool::new(false);

        let decode_for_cap = |cap: crate::display_profile::HdrDisplayCap| {
            let env = DecodeEnv {
                background: [255, 255, 255],
                icm: true,
                backend: Backend::Hardware,
                wide_allowed: true,
                viewport: (640, 480),
                hdr_headroom_stops: cap.headroom_stops(),
            };
            let mut out = Vec::new();
            crate::loader::decode_bytes_to_sink(&bytes, env, &term, None, &mut |r| out.push(r));
            assert_eq!(out.len(), 2, "expected [FirstFrame, Complete]");
            assert!(matches!(out[1], LoadReply::Complete));
            match out.into_iter().next() {
                Some(LoadReply::FirstFrame { frame, .. }) => frame,
                other => panic!("expected FirstFrame, got {other:?}"),
            }
        };

        // Hidden 640x480 test HWND — no visible window flash, no OS setting changes.
        // SAFETY: built-in STATIC class, hidden WS_POPUP; destroyed before test exit.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                640,
                480,
                None,
                None,
                None,
                None,
            )
        }
        .expect("CreateWindowExW(STATIC) failed");

        struct HwndGuard(HWND);
        impl Drop for HwndGuard {
            fn drop(&mut self) {
                // SAFETY: destroys the test HWND created above.
                let _ = unsafe { DestroyWindow(self.0) };
            }
        }
        let _guard = HwndGuard(hwnd);

        let low = compute_hdr_cap(
            Some(0x3),
            Some(2),
            Some(2750), // 220 nit
            Some(DxgiHdrOutput {
                is_hdr_colorspace: true,
                max_luminance_nits: 211, // 211.2 rounded
            }),
        );
        let high = compute_hdr_cap(
            Some(0x3),
            Some(2),
            Some(2750), // 220 nit unchanged
            Some(DxgiHdrOutput {
                is_hdr_colorspace: true,
                max_luminance_nits: 943, // 942.857 rounded
            }),
        );
        assert!(low.hdr_active && high.hdr_active);
        assert_eq!(low.headroom_stops(), 0.0);
        assert_eq!(low.effective_white_mscale(), 0);
        assert_eq!(low.hdr_white_mscale(), 2750);
        assert!((high.headroom_stops() - 2.100).abs() < 0.002);
        assert_eq!(high.effective_white_mscale(), 2750);
        assert_eq!(high.hdr_white_mscale(), 2750);

        let (mut gpu, eff) = create(
            hwnd,
            hwnd,
            RendererKind::D2d,
            OutputSurface::AcScRgb,
            ContentSpace::F16P3,
        )
        .expect("hardware AcScRgb GpuStack create failed");
        assert_eq!(eff, RendererKind::D2d);

        let measure_fp16 = |halves: &[u16], w: u32, h: u32, plan: Option<&DrawPlan>, ws: f32| {
            let bg = (
                crate::pixels::f16_bits_to_f32(halves[0]),
                crate::pixels::f16_bits_to_f32(halves[1]),
                crate::pixels::f16_bits_to_f32(halves[2]),
                crate::pixels::f16_bits_to_f32(halves[3]),
            );
            let mut non_finite = 0usize;
            let mut bad_alpha = 0usize;
            let mut ys = Vec::new();
            let (x0, y0, x1, y1) = match plan {
                Some(p) => (
                    p.dx.clamp(0, w as i32) as u32,
                    p.dy.clamp(0, h as i32) as u32,
                    (p.dx + p.rw).clamp(0, w as i32) as u32,
                    (p.dy + p.rh).clamp(0, h as i32) as u32,
                ),
                None => (0, 0, 0, 0),
            };
            for y in 0..h {
                for x in 0..w {
                    let o = ((y * w + x) as usize) * 4;
                    let r = crate::pixels::f16_bits_to_f32(halves[o]);
                    let g = crate::pixels::f16_bits_to_f32(halves[o + 1]);
                    let b = crate::pixels::f16_bits_to_f32(halves[o + 2]);
                    let a = crate::pixels::f16_bits_to_f32(halves[o + 3]);
                    if !(r.is_finite() && g.is_finite() && b.is_finite() && a.is_finite()) {
                        non_finite += 1;
                        continue;
                    }
                    if (a - 1.0).abs() > 0.02 {
                        bad_alpha += 1;
                    }
                    if x >= x0 && x < x1 && y >= y0 && y < y1 {
                        ys.push(0.2126 * r + 0.7152 * g + 0.0722 * b);
                    }
                }
            }
            ys.sort_by(|a, b| a.total_cmp(b));
            let (p50, p95, max_y, gt_sdr_pct) = if ys.is_empty() {
                (0.0, 0.0, 0.0, 0.0)
            } else {
                let n = ys.len();
                let q = |p: f64| ys[((n - 1) as f64 * p).round() as usize];
                let gt = ys.iter().filter(|&&v| v > ws * 1.005).count();
                (q(0.50), q(0.95), ys[n - 1], 100.0 * gt as f64 / n as f64)
            };
            (bg, non_finite, bad_alpha, p50, p95, max_y, gt_sdr_pct)
        };

        let make_plan = |mw: u32, mh: u32| {
            // Fit 3072x4096 inside 640x480 -> 360x480 centered at dx=140, dy=0.
            let rh = 480i32;
            let rw = ((i64::from(mw) * i64::from(rh)) / i64::from(mh)) as i32;
            DrawPlan {
                bg: [255, 255, 255],
                dx: (640 - rw) / 2,
                dy: 0,
                rw,
                rh,
                cw: 640,
                ch: 480,
                interp: D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
            }
        };

        let mut cache = crate::mip::LevelCache::new(crate::mip::LEVEL_CACHE_BYTES);
        let query = DisplayProfileQuery::Profile(DisplayProfileSpace::Custom);

        // ---- Phase 1: Low (peak=211.2 <= sdr_white=220) ----
        let f_low1 = decode_for_cap(low);
        assert_eq!(f_low1.content_space, ContentSpace::F16P3);
        assert!(
            f_low1.has_gain_map(),
            "low-peak SDR fallback must keep has_gain_map"
        );
        let raw_arm1 = crate::transform_stage::display_arm(
            Backend::Hardware,
            query,
            AcState::On,
            f_low1.content_space,
            false,
            false,
            false,
            gpu.face,
        );
        let (arm1, ms1) = resolve_display_intent_for_hdr(raw_arm1, gpu.face, low);
        assert_eq!((arm1, ms1), (DisplayArm::P3ToScRgb, 2750));
        gpu.sync_display_intent(arm1, None, ms1);
        let plan1 = make_plan(f_low1.width, f_low1.height);
        let mut src1 = MasterLevels {
            master: Some(&f_low1),
            cache: &mut cache,
            frame_gen: 1,
        };
        gpu.prepare(
            1,
            (f_low1.width, f_low1.height),
            f_low1.content_space,
            &plan1,
            Diagnostics::default(),
            &mut src1,
        )
        .expect("phase 1 prepare");
        gpu.draw_pass(plan1.bg, Some(&plan1))
            .expect("phase 1 draw_pass");
        let DumpPixels::ScRgbHalves { w, h, halves } =
            gpu.dump_readback(640, 480).expect("phase 1 readback")
        else {
            panic!("expected FP16 readback");
        };
        // SAFETY: live test swapchain.
        let hr1 = unsafe { gpu.swapchain.Present(0, DXGI_PRESENT(0)) };
        assert!(hr1.is_ok(), "phase 1 Present failed: {hr1:?}");
        assert!(gpu.take_display_failure().is_none());
        let (bg1, nf1, ba1, p50_1, p95_1, max_1, gt1) =
            measure_fp16(&halves, w, h, Some(&plan1), 2.75);
        println!(
            "[HOT-PHASE-1 LOW 211] space={:?} has_gm={} arm={arm1:?} mscale={ms1} bg=({:.4},{:.4},{:.4},a={:.4}) nf={nf1} ba={ba1} absY(p50={:.4},p95={:.4},max={:.4}) relY_max={:.4} gt_sdr={:.2}%",
            f_low1.content_space,
            f_low1.has_gain_map(),
            bg1.0,
            bg1.1,
            bg1.2,
            bg1.3,
            p50_1,
            p95_1,
            max_1,
            max_1 / 2.75,
            gt1
        );
        assert_eq!((nf1, ba1), (0, 0));
        assert!((bg1.0 - 2.75).abs() < 0.01 && (bg1.3 - 1.0).abs() < 0.01);
        assert!(
            (max_1 - 2.75).abs() < 0.05,
            "phase 1 P3 SDR max must be ~2.75, got {max_1}"
        );
        assert_eq!(gt1, 0.0);

        // ---- Phase 2: Hot transition Low (211.2) -> High (942.857) ----
        assert!(freshness_changed_with_hdr(
            Some("p"),
            Some("p"),
            AcState::On,
            AcState::On,
            low,
            high
        ));
        assert!(hdr_decode_inputs_changed(low, high));
        let rederive_up = plan_hdr_rederive(HdrRederiveInput {
            current_is_hdr_or_gm: f_low1.has_gain_map(),
            current_is_scrgb: false,
            hdr_usable: true,
            has_nav_current: true,
            has_session: false,
            last_cache_is_hdr_or_gm: true,
            preload_loading: true,
            preload_is_hdr_or_gm: false,
            preload_activating: false,
        });
        assert!(rederive_up.drop_last_cache && rederive_up.drop_preload);
        assert_eq!(rederive_up.action, HdrRederiveAction::Refresh);

        let f_high = decode_for_cap(high);
        assert_eq!(f_high.content_space, ContentSpace::F16ScRgbHdr);
        assert!(f_high.has_gain_map());
        let raw_arm2 = crate::transform_stage::display_arm(
            Backend::Hardware,
            query,
            AcState::On,
            f_high.content_space,
            false,
            false,
            false,
            gpu.face,
        );
        let (arm2, ms2) = resolve_display_intent_for_hdr(raw_arm2, gpu.face, high);
        assert_eq!((arm2, ms2), (DisplayArm::ScRgbDirect, 2750));
        gpu.sync_display_intent(arm2, None, ms2);
        let plan2 = make_plan(f_high.width, f_high.height);
        let mut src2 = MasterLevels {
            master: Some(&f_high),
            cache: &mut cache,
            frame_gen: 2,
        };
        gpu.prepare(
            2,
            (f_high.width, f_high.height),
            f_high.content_space,
            &plan2,
            Diagnostics::default(),
            &mut src2,
        )
        .expect("phase 2 prepare");
        gpu.draw_pass(plan2.bg, Some(&plan2))
            .expect("phase 2 draw_pass");
        let DumpPixels::ScRgbHalves { w, h, halves } =
            gpu.dump_readback(640, 480).expect("phase 2 readback")
        else {
            panic!("expected FP16 readback");
        };
        // SAFETY: live test swapchain.
        let hr2 = unsafe { gpu.swapchain.Present(0, DXGI_PRESENT(0)) };
        assert!(hr2.is_ok(), "phase 2 Present failed: {hr2:?}");
        assert!(gpu.take_display_failure().is_none());
        let (bg2, nf2, ba2, p50_2, p95_2, max_2, gt2) =
            measure_fp16(&halves, w, h, Some(&plan2), 2.75);
        println!(
            "[HOT-PHASE-2 HIGH 943] space={:?} has_gm={} arm={arm2:?} mscale={ms2} bg=({:.4},{:.4},{:.4},a={:.4}) nf={nf2} ba={ba2} absY(p50={:.4},p95={:.4},max={:.4}) relY_max={:.4} gt_sdr={:.2}%",
            f_high.content_space,
            f_high.has_gain_map(),
            bg2.0,
            bg2.1,
            bg2.2,
            bg2.3,
            p50_2,
            p95_2,
            max_2,
            max_2 / 2.75,
            gt2
        );
        assert_eq!((nf2, ba2), (0, 0));
        assert!((bg2.0 - 2.75).abs() < 0.01 && (bg2.3 - 1.0).abs() < 0.01);
        assert!(max_2 > 7.5, "phase 2 HDR max must exceed 7.5, got {max_2}");
        assert!(
            gt2 > 14.0,
            "phase 2 >SDR white ratio must exceed 14%, got {gt2}%"
        );

        // ---- Phase 3a: Transient paint race on High (942.857) -> Low (211.2)
        //      while F16ScRgbHdr is still present before re-decode completes ----
        let raw_arm3t = crate::transform_stage::display_arm(
            Backend::Hardware,
            query,
            AcState::On,
            f_high.content_space,
            false,
            false,
            false,
            gpu.face,
        );
        let (arm3t, ms3t) = resolve_display_intent_for_hdr(raw_arm3t, gpu.face, low);
        assert_eq!((arm3t, ms3t), (DisplayArm::WideBlank, 2750));
        gpu.sync_display_intent(arm3t, None, ms3t);
        gpu.draw_pass([255, 255, 255], None)
            .expect("phase 3a transient blank draw_pass must succeed without AcFace failure");
        let DumpPixels::ScRgbHalves { w, h, halves } =
            gpu.dump_readback(640, 480).expect("phase 3a readback")
        else {
            panic!("expected FP16 readback");
        };
        // SAFETY: live test swapchain.
        let hr3t = unsafe { gpu.swapchain.Present(0, DXGI_PRESENT(0)) };
        assert!(hr3t.is_ok());
        assert!(
            gpu.take_display_failure().is_none(),
            "transient High->Low paint MUST NOT record an AcFace failure or latch AC off"
        );
        let (bg3t, nf3t, ba3t, ..) = measure_fp16(&halves, w, h, None, 2.75);
        println!(
            "[HOT-PHASE-3A TRANSIENT 943->211] arm={arm3t:?} mscale={ms3t} bg=({:.4},{:.4},{:.4},a={:.4}) nf={nf3t} ba={ba3t} ac_failure=none",
            bg3t.0, bg3t.1, bg3t.2, bg3t.3
        );
        assert_eq!((nf3t, ba3t), (0, 0));
        assert!((bg3t.0 - 2.75).abs() < 0.01 && (bg3t.3 - 1.0).abs() < 0.01);

        // ---- Phase 3b: Re-derived Low (peak=211.2) on the SAME GpuStack ----
        let rederive_down = plan_hdr_rederive(HdrRederiveInput {
            current_is_hdr_or_gm: true,
            current_is_scrgb: true,
            hdr_usable: false,
            has_nav_current: true,
            has_session: false,
            last_cache_is_hdr_or_gm: true,
            preload_loading: true,
            preload_is_hdr_or_gm: true,
            preload_activating: false,
        });
        assert!(rederive_down.drop_last_cache && rederive_down.drop_preload);
        assert_eq!(rederive_down.action, HdrRederiveAction::Refresh);

        let f_low2 = decode_for_cap(low);
        assert_eq!(f_low2.content_space, ContentSpace::F16P3);
        assert!(f_low2.has_gain_map());
        let raw_arm3 = crate::transform_stage::display_arm(
            Backend::Hardware,
            query,
            AcState::On,
            f_low2.content_space,
            false,
            false,
            false,
            gpu.face,
        );
        let (arm3, ms3) = resolve_display_intent_for_hdr(raw_arm3, gpu.face, low);
        assert_eq!((arm3, ms3), (DisplayArm::P3ToScRgb, 2750));
        gpu.sync_display_intent(arm3, None, ms3);
        let plan3 = make_plan(f_low2.width, f_low2.height);
        let mut src3 = MasterLevels {
            master: Some(&f_low2),
            cache: &mut cache,
            frame_gen: 3,
        };
        gpu.prepare(
            3,
            (f_low2.width, f_low2.height),
            f_low2.content_space,
            &plan3,
            Diagnostics::default(),
            &mut src3,
        )
        .expect("phase 3b prepare");
        gpu.draw_pass(plan3.bg, Some(&plan3))
            .expect("phase 3b draw_pass");
        let DumpPixels::ScRgbHalves { w, h, halves } =
            gpu.dump_readback(640, 480).expect("phase 3b readback")
        else {
            panic!("expected FP16 readback");
        };
        // SAFETY: live test swapchain.
        let hr3 = unsafe { gpu.swapchain.Present(0, DXGI_PRESENT(0)) };
        assert!(hr3.is_ok());
        assert!(gpu.take_display_failure().is_none());
        let (bg3, nf3, ba3, p50_3, p95_3, max_3, gt3) =
            measure_fp16(&halves, w, h, Some(&plan3), 2.75);
        println!(
            "[HOT-PHASE-3B LOW 211] space={:?} has_gm={} arm={arm3:?} mscale={ms3} bg=({:.4},{:.4},{:.4},a={:.4}) nf={nf3} ba={ba3} absY(p50={:.4},p95={:.4},max={:.4}) relY_max={:.4} gt_sdr={:.2}%",
            f_low2.content_space,
            f_low2.has_gain_map(),
            bg3.0,
            bg3.1,
            bg3.2,
            bg3.3,
            p50_3,
            p95_3,
            max_3,
            max_3 / 2.75,
            gt3
        );
        assert_eq!((nf3, ba3), (0, 0));
        assert!((bg3.0 - 2.75).abs() < 0.01 && (bg3.3 - 1.0).abs() < 0.01);
        assert!(
            (max_3 - 2.75).abs() < 0.05,
            "phase 3b must return cleanly to 2.75 SDR, got {max_3}"
        );
        assert_eq!(gt3, 0.0);

        // ---- Phase 4: Re-recovery Low (211.2) -> High (942.857) proves AC not latched ----
        gpu.sync_display_intent(arm2, None, ms2);
        let mut src4 = MasterLevels {
            master: Some(&f_high),
            cache: &mut cache,
            frame_gen: 4,
        };
        gpu.prepare(
            4,
            (f_high.width, f_high.height),
            f_high.content_space,
            &plan2,
            Diagnostics::default(),
            &mut src4,
        )
        .expect("phase 4 prepare");
        gpu.draw_pass(plan2.bg, Some(&plan2))
            .expect("phase 4 draw_pass");
        let DumpPixels::ScRgbHalves { w, h, halves } =
            gpu.dump_readback(640, 480).expect("phase 4 readback")
        else {
            panic!("expected FP16 readback");
        };
        // SAFETY: live test swapchain.
        let hr4 = unsafe { gpu.swapchain.Present(0, DXGI_PRESENT(0)) };
        assert!(hr4.is_ok());
        assert!(gpu.take_display_failure().is_none());
        let (bg4, nf4, ba4, p50_4, p95_4, max_4, gt4) =
            measure_fp16(&halves, w, h, Some(&plan2), 2.75);
        println!(
            "[HOT-PHASE-4 HIGH 943 RECOVERED] arm={arm2:?} mscale={ms2} bg=({:.4},{:.4},{:.4},a={:.4}) nf={nf4} ba={ba4} absY(p50={:.4},p95={:.4},max={:.4}) relY_max={:.4} gt_sdr={:.2}%",
            bg4.0,
            bg4.1,
            bg4.2,
            bg4.3,
            p50_4,
            p95_4,
            max_4,
            max_4 / 2.75,
            gt4
        );
        assert_eq!((nf4, ba4), (0, 0));
        assert!((bg4.0 - 2.75).abs() < 0.01);
        assert!(max_4 > 7.5 && gt4 > 14.0);
    }
}
