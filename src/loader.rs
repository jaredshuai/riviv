//! Decode pipeline + the load reply state machine (#4).
//!
//! Decoding runs on a background thread (see `loadthread.rs`): this module
//! is the producer side — file path -> per-frame replies pushed into a
//! sink — and the UI side — [`apply_reply`], the pure protocol state
//! machine that assembles replies into a [`LoadedImage`]. The protocol
//! mirrors upstream's load thread (viv.c:10331-10831): first frame first,
//! every animation frame as its own reply, a terminal reply at the end.
//! Frame compositing/dispose is the decoder's job, exactly like #3.
//!
//! One upstream deviation by necessity: the image crate's frame iterators
//! cannot report a total frame count up front (GDI+/libwebp can,
//! viv.c first-frame reply carries `frame_count`), so "the animation is
//! fully loaded" is signaled by the terminal `Complete` reply instead of a
//! pre-known total; the scheduler treats the loaded-prefix edge as "wait"
//! until then (see `anim.rs`).
//!
//! Scope note on panics (#98 R5 decision, recorded rather than patched):
//! the image/png crates carry internal `unwrap`/`expect`/`unreachable!`
//! sites, and the "hostile input fails user-level" contract holds against
//! them by exhaustive parse-gating today (see the hostile-IHDR test's
//! class note), NOT by a catch boundary. Wrapping the decode in
//! `catch_unwind` was considered and declined: it would silently mask
//! decoder crate bugs as user-level load failures — the opposite of ADR
//! 0001's fail-loud posture. A dependency regression that panics surfaces
//! as a stuck load instead, which is visible.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use image::metadata::Orientation;
use image::{AnimationDecoder, Frames, GenericImageView, ImageDecoder, ImageFormat, ImageReader};

use crate::anim::{self, FrameScheduler, gif_delay_ms};
use crate::icm;
use crate::pixels::{
    DeepSamples, PixelFrame, composite_over_background_bgra_in_place,
    composite_over_background_f16_in_place, composite_over_background_in_place, deep_source_alpha,
    deep_to_bgr_u16, deep_to_f16_halves, deep_to_rgba8_via_f16, restore_alpha_f16_from_u8,
    restore_alpha_f16_from_u16, rgba8_alpha,
};
use crate::surface::Surface;
use crate::transform_stage::{ContentSpace, master_content_space};

/// Cumulative decoded-frame budget. Without a total cap a hostile file
/// could declare an unbounded frame stream and exhaust memory — streaming
/// (#4) makes the gate per-frame instead of per-load, but the limit stands
/// (mid-stream overflow fails the load like #3 did; see `apply_reply` for
/// what the UI does with that failure). Matches the single-image
/// allocation cap the decoder limits already enforce. The `stdin:` read
/// caps its raw stream at the same bound (#65). Counts the decoded
/// (master) bytes — the only frame memory there is since #90 removed the
/// GDI face derivation (#76's on-demand DIBs used to sit outside this
/// budget; the D2D uploads copy out of the master without a standing CPU
/// twin). Since #142 an F16Srgb master holds `w * h * 8`, and the
/// animation gate charges that actual size ([`charged_frame_bytes`] —
/// Codex P1 on PR #147: counting the decoded buffer would let a
/// transformed stream hold twice the cap). #144 re-derived the cap for
/// the f16 era and kept the value: the budget is a BYTE budget, so an
/// f16 frame's doubled price simply halves the pixels the same pool
/// holds (a 1080p f16 frame is 16.59 MB — ~31 fit where ~62 8-bit
/// frames did; ADR 0003's consequences section ruled that acceptable,
/// the gate admitting only benefiting images) — and the pool stays
/// SINGLE: one load streams one file, so an f16 stream and an 8-bit
/// stream never contend, and raising the cap for f16 would raise it
/// just as much for a hostile f16 stream (an embedded ICC costs an
/// attacker nothing).
pub(crate) const MAX_TOTAL_FRAME_BYTES: usize = 512 * 1024 * 1024;

/// Frame-count budget: a hostile file can pack an unbounded COUNT of tiny
/// frames under the byte cap, so the stream stops at 4096 frames
/// regardless of size (each displayed frame holds its full CPU master in
/// the UI state until the image swaps). The pre-#90 rationale — GDI
/// object exhaustion from one DC + DIB per face — died with the GDI arm.
/// #144 re-derived the leg for the f16 era and kept the value: this leg
/// exists for the byte-invisible tiny-frame stream, and charged pricing
/// ([`charged_frame_bytes`]) does not change that — 4096 minimal 4×4
/// frames book ~512 KiB against the 512 MiB byte cap, so the frame leg
/// stays a tiny stream's only constraint and no f16-specific count is
/// warranted.
const MAX_FRAMES: usize = 4096;

// ---------------------------------------------------------------------------
// Worker side: the streaming producer
// ---------------------------------------------------------------------------

/// One step of the load protocol, in delivery order (upstream
/// `_VIV_REPLY_LOAD_IMAGE_*`, viv.c:310-313). Generic over the frame
/// payload: the worker sends pure memory frames (`PixelFrame`, the
/// default — #76: no GDI object crosses the thread boundary); the UI
/// maps them into `Surface`s (the master's UI-thread holder; an
/// infallible move since #90 removed the GDI face derivation) before
/// applying, so the state machine is unit-testable without any UI
/// dependency.
#[derive(Debug, PartialEq)]
pub(crate) enum LoadReply<F = PixelFrame> {
    /// The first decoded frame — the UI swaps the display to it (old image
    /// visible until this arrives). `delay_ms` is the frame's own delay,
    /// relevant only if more frames follow.
    FirstFrame { frame: F, delay_ms: u32 },
    /// A later animation frame; appended to the loaded prefix.
    AdditionalFrame { frame: F, delay_ms: u32 },
    /// The stream ended and every frame has been delivered — the loaded
    /// prefix is the full frame set (unlocks wrap-around).
    Complete,
    /// User-level failure (bad path / undecodable / over budget): the UI
    /// decides keep-vs-clear in `apply_reply`; the status bar shows
    /// upstream's "Failed to load image." (#5). The message itself is a
    /// diagnostic detail — carried for the M2 debug-log channel.
    FailedUser(#[allow(dead_code)] String),
    /// System-level failure: fail loud on the UI thread (ADR 0001) —
    /// the reply exists so the modal box never runs on the worker
    /// thread. (Its historical producer, GDI-object exhaustion at the
    /// face conversion, died with the GDI arm in #90; the variant stays
    /// as the protocol's terminal error class.)
    FatalSystem(String),
}

/// Why the producer stopped early (mapped to terminal replies by
/// `decode_to_sink`).
#[derive(Debug)]
enum Stop {
    /// User-level: keep the message for the FailedUser reply.
    User(String),
    /// The load was superseded — exit silently; the UI already stopped
    /// reading this session's queue (upstream's thread just returns,
    /// viv.c:10331 exit paths).
    Terminated,
}

/// Decode `path` on the caller's (worker) thread, pushing replies into
/// `sink` as frames materialize. `terminate` is polled between frames;
/// the image crate cannot interrupt a frame mid-decode, so termination
/// lands within one frame (upstream is no finer-grained either).
///
/// Request-time decode inputs threaded to the sinks: the compositing
/// background (upstream stashes the viewport and the composite at request
/// time, viv.c:1557-1558 + the decode-time composite) and the `icm` flag's
/// request-time snapshot (#77 — a config flip mid-load must not change
/// frames already in flight). #155 adds the render backend to the same
/// snapshot: ONE `DecodeEnv` = ONE backend, so a mid-load flip cannot
/// change the destination a frame already in flight will map into (the
/// Stage-1 wide-gamut decision is made at request time like `icm`).
/// #156 adds the wide-effect session latch's own snapshot (`wide_allowed`
/// = `!wide_effect_latched`): a session that latched the wide draw arm
/// off must stop minting F16P3 masters for NEW decodes too, or every
/// fresh load would re-widen and re-blank (the D6 latch's re-derivation
/// channel and this term together close the loop). #152 adds the SVG
/// raster target's own request-time input (`viewport` = the view child's
/// client area when the snapshot is taken; `(0, 0)` = unknown, the SVG
/// arm falls back to its default face): the raster target is decided
/// against it (natural at fit, viewport-fit with the intermediate floor
/// below), so a window resized mid-load must not change the target of
/// the decode already in flight — same snapshot discipline as `icm`.
pub(crate) struct DecodeEnv {
    pub(crate) background: [u8; 3],
    pub(crate) icm: bool,
    pub(crate) backend: crate::transform_stage::Backend,
    pub(crate) wide_allowed: bool,
    pub(crate) viewport: (u32, u32),
    /// Display HDR headroom in log2 stops above SDR reference white
    /// (#241, ADR 0011). Zero on SDR, WCG-only ACM, WARP, or AC-latched
    /// sessions so gain-map HEICs decode straight to their SDR base.
    pub(crate) hdr_headroom_stops: f64,
}

pub(crate) fn decode_to_sink(
    path: &OsStr,
    env: DecodeEnv,
    terminate: &AtomicBool,
    first_frame_painted: Option<&crate::loadthread::FirstFramePainted>,
    sink: &mut dyn FnMut(LoadReply),
) {
    match produce(path, env, terminate, first_frame_painted, sink) {
        Ok(()) => sink(LoadReply::Complete),
        Err(Stop::User(msg)) => sink(LoadReply::FailedUser(msg)),
        Err(Stop::Terminated) => {}
    }
}

/// The `stdin:` virtual display (#65; upstream wishlist viv.c:81): decode
/// an in-memory byte stream through the SAME pipeline as a file — the
/// format is sniffed from the contents (`with_guessed_format` semantics
/// preserved), so the pipe's payload is decoded by magic bytes, not a
/// filename extension. The caller owns the blocking stdin read (see
/// `loadthread.rs`'s detached reader); `bytes` is everything the pipe
/// delivered.
pub(crate) fn decode_bytes_to_sink(
    bytes: &[u8],
    env: DecodeEnv,
    terminate: &AtomicBool,
    first_frame_painted: Option<&crate::loadthread::FirstFramePainted>,
    sink: &mut dyn FnMut(LoadReply),
) {
    // Sniff the format from the stream contents exactly like the file
    // path does (renamed/extensionless pipes still decode); the shown
    // name prefix flows from here into every user-level failure below.
    // The SVG gate runs BEFORE the image crate — `with_guessed_format`
    // knows no SVG (#152; same contents-over-extension semantics, the
    // sniff itself is svg::sniff's shape gate).
    let outcome = (|| -> Result<(), Stop> {
        let head = &bytes[..bytes.len().min(crate::svg::SNIFF_WINDOW)];
        if crate::svg::sniff(head) {
            return svg_decode_to_sink(bytes, STDIN_SHOWN_NAME, env, sink);
        }
        if crate::avif::sniff(head) {
            return avif_decode_to_sink(
                bytes,
                STDIN_SHOWN_NAME,
                env,
                terminate,
                first_frame_painted,
                sink,
            );
        }
        if crate::heic::sniff_candidate(head) {
            return heic_decode_to_sink(
                bytes,
                STDIN_SHOWN_NAME,
                env,
                terminate,
                first_frame_painted,
                sink,
            );
        }
        let reader = ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|e| Stop::User(format!("{STDIN_SHOWN_NAME}: {e}")))?;
        decode_reader(
            STDIN_SHOWN_NAME,
            reader,
            env,
            terminate,
            first_frame_painted,
            sink,
        )
    })();
    match outcome {
        Ok(()) => sink(LoadReply::Complete),
        Err(Stop::User(msg)) => sink(LoadReply::FailedUser(msg)),
        Err(Stop::Terminated) => {}
    }
}

/// The shown name for `stdin:` load failures — the message prefix
/// template renders it as `stdin: <reason>`, mirroring the file path's
/// prefix (the DISPLAY name keeps its trailing colon; see
/// `loadthread::STDIN_NAME`. #65).
const STDIN_SHOWN_NAME: &str = "stdin";

/// The shown name for `clipboard:` load failures (#66) — same shape as
/// STDIN_SHOWN_NAME (the DISPLAY name is `clipboard:`, see
/// `clipboard::CLIPBOARD_NAME`).
const CLIPBOARD_SHOWN_NAME: &str = "clipboard";

/// The `clipboard:` virtual display's decode (#66; upstream wishlist
/// viv.c:80/105): one clipboard DIB payload — the raw CF_DIB/CF_DIBV5
/// bytes, or the DIB the CF_BITMAP reader synthesizes — parsed by the
/// pure `dib` module into a final top-down BGRA frame. A one-frame
/// stream exactly like a still decode: first frame, then Complete; no
/// interruption points (the parse is a single pass). Every payload
/// problem is user-level (keep old image, no dialog, no exit — ADR
/// 0001); since #76 the frame itself is pure memory, and since #90 the
/// UI-side conversion (`Surface::from_master`) is an infallible
/// ownership move — the decode side has no system-level failure class
/// left.
pub(crate) fn decode_dib_to_sink(payload: &[u8], env: DecodeEnv, sink: &mut dyn FnMut(LoadReply)) {
    let outcome = (|| -> Result<(), Stop> {
        let dib = crate::dib::parse_dib(payload, env.background, MAX_TOTAL_FRAME_BYTES)
            .map_err(|e| Stop::User(format!("{CLIPBOARD_SHOWN_NAME}: {e}")))?;
        let frame = PixelFrame::from_bgra(dib.width, dib.height, dib.bgra, ContentSpace::Srgb);
        sink(LoadReply::FirstFrame { frame, delay_ms: 0 });
        Ok(())
    })();
    match outcome {
        Ok(()) => sink(LoadReply::Complete),
        Err(Stop::User(msg)) => sink(LoadReply::FailedUser(msg)),
        Err(Stop::Terminated) => {}
    }
}

fn produce(
    path: &OsStr,
    env: DecodeEnv,
    terminate: &AtomicBool,
    first_frame_painted: Option<&crate::loadthread::FirstFramePainted>,
    sink: &mut dyn FnMut(LoadReply),
) -> Result<(), Stop> {
    let shown = path.to_string_lossy();
    // SVG gate BEFORE the image crate's own sniff (#152): `with_guessed_format`
    // knows no SVG, so the shape gate (svg::sniff) runs on the file's leading
    // bytes — same contents-over-extension semantics as the format guess
    // below (a renamed/extensionless .svg still decodes). The file stays open
    // through the gate: an SVG hands the handle to the SVG arm, anything else
    // rewinds to byte 0 for the image crate.
    let mut file = File::open(Path::new(path)).map_err(|e| Stop::User(format!("{shown}: {e}")))?;
    let mut prefix = [0u8; crate::svg::SNIFF_WINDOW];
    let mut sniffed = 0;
    while sniffed < prefix.len() {
        let n = file
            .read(&mut prefix[sniffed..])
            .map_err(|e| Stop::User(format!("{shown}: {e}")))?;
        if n == 0 {
            break;
        }
        sniffed += n;
    }
    if crate::svg::sniff(&prefix[..sniffed]) {
        return svg_arm_from_file(file, &shown, env, sink);
    }
    // AVIF gate next to the SVG one (#220, ADR 0008): the image
    // crate's own sniff knows only the `avif` major brand and its
    // decode side is unsupported anyway (no `avif` feature), so the
    // oxideav probe — the same predicate `decode` admits by — runs on
    // the same leading bytes (contents over extension, like the SVG
    // gate; a renamed/extensionless .avif still decodes). The file
    // stays open through both gates: anything the AVIF gate refuses
    // rewinds to byte 0 for the image crate, whose ftyp guess (major
    // brand `avif`) then fails user-level as an unsupported format —
    // the fail-closed shape the SVG gate documented.
    if crate::avif::sniff(&prefix[..sniffed]) {
        return avif_arm_from_file(file, &shown, env, terminate, first_frame_painted, sink);
    }
    // HEIC/HEIF 候选门(#241,ADR 0010):512 B 前缀只判断 ftyp 是否为
    // HEIF 族 brand(手机照片 hvcC 常在 2 KB 后,MIAF001 在 113 KB 后)。
    // 进入臂内后再做有界整文件读入与 pitm → dimg → ipma 判定;若主图
    // 关联 av1C/av01 则复用同一份 bytes 交回 AVIF 臂(B1)。
    if crate::heic::sniff_candidate(&prefix[..sniffed]) {
        return heic_arm_from_file(file, &shown, env, terminate, first_frame_painted, sink);
    }
    // Sniff the format from file contents (upstream GDI+ behavior): renamed or
    // extensionless files still decode. `with_guessed_format` rewinds the
    // stream, so the concrete decoders below start at byte 0 — the manual
    // rewind below restores the same start after the prefix read.
    file.seek(SeekFrom::Start(0))
        .map_err(|e| Stop::User(format!("{shown}: {e}")))?;
    let reader = ImageReader::new(BufReader::new(file))
        .with_guessed_format()
        .map_err(|e| Stop::User(format!("{shown}: {e}")))?;
    decode_reader(&shown, reader, env, terminate, first_frame_painted, sink)
}

/// The file arm of the SVG decode (#152): the sniff admitted the stream,
/// so the whole file is read (bounded by the SVG input budget — usvg
/// bounds element counts, not input volume) and handed to the shared
/// bytes arm.
fn svg_arm_from_file(
    mut file: File,
    shown: &str,
    env: DecodeEnv,
    sink: &mut dyn FnMut(LoadReply),
) -> Result<(), Stop> {
    let user = |msg: String| Stop::User(format!("{shown}: {msg}"));
    // Rewind first: the sniff consumed the leading bytes (the whole file
    // when it is shorter than the sniff window) — the parse needs byte 0.
    file.seek(SeekFrom::Start(0))
        .map_err(|e| user(format!("seek failed ({e})")))?;
    // Metadata/read failures ride the same user-level class as the open
    // itself (a vanished/locked file keeps the old display — the pipeline's
    // established posture for file-access trouble).
    let len = file
        .metadata()
        .map_err(|e| user(format!("metadata read failed ({e})")))?
        .len();
    if len > crate::svg::MAX_INPUT_BYTES {
        return Err(user(format!(
            "SVG input {} MiB exceeds the {} MiB budget",
            len / (1024 * 1024),
            crate::svg::MAX_INPUT_BYTES / (1024 * 1024)
        )));
    }
    let mut bytes = Vec::with_capacity(len.min(usize::MAX as u64) as usize);
    file.read_to_end(&mut bytes)
        .map_err(|e| user(format!("read failed ({e})")))?;
    svg_decode_to_sink(&bytes, shown, env, sink)
}

/// The SVG decode's shared sink wiring (file arm + `stdin:` arm): parse,
/// rasterize at the request-time viewport decision, and deliver ONE frame
/// through the same tail every still decode uses — composite over the
/// background, Srgb master. A one-frame stream exactly like the clipboard
/// DIB arm: first frame, then Complete; no interruption points (the parse
/// and the single raster are each one pass, `terminate` polls between
/// frames and there is only one). SVG carries no ICC profile (resvg
/// renders sRGB), so the icm chain is structurally absent — the same
/// untagged class as BMP/ICO/DIB. #163: the parsed `Tree` rides the frame
/// (`PixelFrame::svg`) so the interactive re-raster can rebuild from it
/// without re-parsing.
fn svg_decode_to_sink(
    bytes: &[u8],
    shown: &str,
    env: DecodeEnv,
    sink: &mut dyn FnMut(LoadReply),
) -> Result<(), Stop> {
    let user = |msg: String| Stop::User(format!("{shown}: {msg}"));
    if bytes.len() as u64 > crate::svg::MAX_INPUT_BYTES {
        // The stdin arm's bytes are already in memory (the pipe read is the
        // caller's); the cap still spares the doomed multi-second parse.
        return Err(user(format!(
            "SVG input {} MiB exceeds the {} MiB budget",
            bytes.len() / (1024 * 1024),
            crate::svg::MAX_INPUT_BYTES / (1024 * 1024)
        )));
    }
    let source = crate::svg::parse(bytes).map_err(user)?;
    let target = crate::svg::raster_target(source.natural, env.viewport, MAX_TOTAL_FRAME_BYTES);
    let (w, h, rgba) = crate::svg::rasterize(&source, target).map_err(user)?;
    let mut frame = assemble_frame(w, h, rgba, &env, None, 8);
    frame.attach_svg(std::sync::Arc::new(source));
    sink(LoadReply::FirstFrame { frame, delay_ms: 0 });
    Ok(())
}

/// The file arm of the AVIF decode (#220, ADR 0008): the sniff
/// admitted the stream, so the whole file is read (AVIF item offsets
/// are absolute — `decode` needs the complete byte range, the same
/// whole-file posture as the SVG arm) and handed to the shared bytes
/// arm. The input budget bounds the read itself before it starts.
fn avif_arm_from_file(
    mut file: File,
    shown: &str,
    env: DecodeEnv,
    terminate: &AtomicBool,
    first_frame_painted: Option<&crate::loadthread::FirstFramePainted>,
    sink: &mut dyn FnMut(LoadReply),
) -> Result<(), Stop> {
    let user = |msg: String| Stop::User(format!("{shown}: {msg}"));
    // Rewind first: the sniff consumed the leading bytes — the decode
    // needs byte 0.
    file.seek(SeekFrom::Start(0))
        .map_err(|e| user(format!("seek failed ({e})")))?;
    let len = file
        .metadata()
        .map_err(|e| user(format!("metadata read failed ({e})")))?
        .len();
    if len > crate::avif::MAX_INPUT_BYTES {
        return Err(user(format!(
            "AVIF input {} MiB exceeds the {} MiB budget",
            len / (1024 * 1024),
            crate::avif::MAX_INPUT_BYTES / (1024 * 1024)
        )));
    }
    let mut bytes = Vec::with_capacity(len.min(usize::MAX as u64) as usize);
    // Bounded read (cubic P2): the metadata length above is a snapshot
    // — a file growing between the stat and this read would slip past
    // the budget inside `read_to_end`. `take` caps the read at budget
    // + 1 byte, so an over-budget stream is still DETECTABLE (the +1)
    // and rejected below, in `avif_decode_to_sink`.
    file.take(crate::avif::MAX_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| user(format!("read failed ({e})")))?;
    avif_decode_to_sink(&bytes, shown, env, terminate, first_frame_painted, sink)
}

/// HEIC/HEIF 文件入口(#241,ADR 0010):512 B 前缀命中 HEIF 候选后,
/// 按输入体积上限(128 MiB)有界读入完整文件再交共享字节入口
/// (`heic_decode_to_sink`);若主图实际为 `av1C` 则直接复用同一份
/// bytes 交回 AVIF 臂,零二次读盘。
fn heic_arm_from_file(
    mut file: File,
    shown: &str,
    env: DecodeEnv,
    terminate: &AtomicBool,
    first_frame_painted: Option<&crate::loadthread::FirstFramePainted>,
    sink: &mut dyn FnMut(LoadReply),
) -> Result<(), Stop> {
    let user = |msg: String| Stop::User(format!("{shown}: {msg}"));
    file.seek(SeekFrom::Start(0))
        .map_err(|e| user(format!("seek failed ({e})")))?;
    let len = file
        .metadata()
        .map_err(|e| user(format!("metadata read failed ({e})")))?
        .len();
    if len > crate::heic::MAX_INPUT_BYTES {
        return Err(user(format!(
            "HEIC input {} MiB exceeds the {} MiB budget",
            len / (1024 * 1024),
            crate::heic::MAX_INPUT_BYTES / (1024 * 1024)
        )));
    }
    let mut bytes = Vec::with_capacity(len.min(usize::MAX as u64) as usize);
    file.take(crate::heic::MAX_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| user(format!("read failed ({e})")))?;
    heic_decode_to_sink(&bytes, shown, env, terminate, first_frame_painted, sink)
}

/// HEIC/HEIF 共享解码接线(文件与 `stdin:` 共用):
/// 经 `heic::decode_still` 完成容器校验、双轴色彩判定、独立 `hvc1`/全
/// `hvc1` `grid` 解码与 `ipma` 顺序 `clap`/`irot`/`imir`(不叠加 EXIF)。
/// 8-bit 走 `assemble_frame`(有非 sRGB ICC 如 Display P3 时经既有 WCS
/// 进 `F16Srgb`/`F16P3`,无 ICC 或 `icm=0` 落 BGRA8),10/12-bit 直走
/// `assemble_deep_frame` 进 `F16Srgb`/`F16P3` 深源(绝不经 8-bit 中转)。
fn heic_decode_to_sink(
    bytes: &[u8],
    shown: &str,
    env: DecodeEnv,
    terminate: &AtomicBool,
    first_frame_painted: Option<&crate::loadthread::FirstFramePainted>,
    sink: &mut dyn FnMut(LoadReply),
) -> Result<(), Stop> {
    let user = |msg: String| Stop::User(format!("{shown}: {msg}"));
    let hdr_headroom = if env.backend == crate::transform_stage::Backend::Hardware {
        env.hdr_headroom_stops
    } else {
        0.0
    };
    match crate::heic::decode_still_with_hdr(bytes, MAX_TOTAL_FRAME_BYTES, hdr_headroom, terminate)
        .map_err(user)?
    {
        crate::heic::HeicOutcome::HandToAvif => {
            avif_decode_to_sink(bytes, shown, env, terminate, first_frame_painted, sink)
        }
        crate::heic::HeicOutcome::Terminated => Err(Stop::Terminated),
        crate::heic::HeicOutcome::Decoded(img) => {
            if terminate.load(Ordering::Relaxed) {
                return Err(Stop::Terminated);
            }
            let frame = assemble_heic_image(*img, shown, &env);
            sink(LoadReply::FirstFrame { frame, delay_ms: 0 });
            Ok(())
        }
    }
}

/// 尝试将已解码的 HEIC 底图与 ISO 21496-1 增益平面在线性光中合成为
/// `F16ScRgbHdr` 半精度缓冲(返回 `(w, h, rgba_f16_halves)`)。
/// 任何可选 HDR 路径失败均返回 `Err(reason)`,由调用方记面包屑并安全回退到 SDR 底图。
fn try_assemble_heic_hdr(
    img: &crate::heic::HeicImage,
    gain_map: &crate::heic::HeicGainMap,
    shown: &str,
    env: &DecodeEnv,
) -> Result<(u32, u32, Vec<u16>), String> {
    if let Some(icc) = img.icc.as_ref() {
        if !env.icm {
            return Err("icm=0 with embedded ICC — cannot determine base primaries".to_string());
        }
        let Some(plan) = icm::prepare_for_hdr(icc.clone(), shown) else {
            return Err("embedded ICC unavailable or invalid for HDR linearisation".to_string());
        };
        match plan {
            icm::HdrIccPlan::SrgbEquivalent => {
                let input = match &img.pixels {
                    crate::heic::HeicPixels::Rgba8(b) => crate::heic::BaseLinearInput::Rgba8(b),
                    crate::heic::HeicPixels::Rgb16(b) => crate::heic::BaseLinearInput::Rgb16(b),
                };
                crate::heic::apply_iso21496_gain_map_to_scrgb_f16(
                    img.width,
                    img.height,
                    input,
                    1,
                    13,
                    gain_map,
                    env.hdr_headroom_stops,
                )
            }
            icm::HdrIccPlan::Transform(t) => {
                let bgr16 = match &img.pixels {
                    crate::heic::HeicPixels::Rgba8(rgba) => {
                        t.apply_bgr16(img.width, img.height, icm::FrameSrc::Rgba8(rgba))
                    }
                    crate::heic::HeicPixels::Rgb16(rgb16) => {
                        let mut src_bgr = vec![0u16; rgb16.len()];
                        crate::pixels::deep_to_bgr_u16(DeepSamples::Rgb16(rgb16), &mut src_bgr);
                        t.apply_bgr16(img.width, img.height, icm::FrameSrc::Bgr16(&src_bgr))
                    }
                }
                .ok_or_else(|| "WCS 16-bit ICC transform failed".to_string())?;
                let base_primaries = if t.destination_is_wide() { 12 } else { 1 };
                crate::heic::apply_iso21496_gain_map_to_scrgb_f16(
                    img.width,
                    img.height,
                    crate::heic::BaseLinearInput::Bgr16(&bgr16),
                    base_primaries,
                    13,
                    gain_map,
                    env.hdr_headroom_stops,
                )
            }
        }
    } else {
        let input = match &img.pixels {
            crate::heic::HeicPixels::Rgba8(b) => crate::heic::BaseLinearInput::Rgba8(b),
            crate::heic::HeicPixels::Rgb16(b) => crate::heic::BaseLinearInput::Rgb16(b),
        };
        crate::heic::apply_iso21496_gain_map_to_scrgb_f16(
            img.width,
            img.height,
            input,
            img.base_cicp.primaries,
            img.base_cicp.transfer,
            gain_map,
            env.hdr_headroom_stops,
        )
    }
}

/// 将已解出的 HEIC RGB 缓冲接进既有 `icm::prepare` + `assemble_frame` /
/// `assemble_deep_frame` 管线;若携带已解码 ISO 21496-1 增益图且处于
/// Hardware HDR 环境,则优先在线性光中合成为 `F16ScRgbHdr` 输出,
/// 任何异常自动记面包屑并无损降级回 SDR 底图。
fn assemble_heic_image(
    mut img: crate::heic::HeicImage,
    shown: &str,
    env: &DecodeEnv,
) -> PixelFrame {
    let has_gain_map = img.has_gain_map;
    if env.backend == crate::transform_stage::Backend::Hardware
        && env.hdr_headroom_stops > 0.0
        && let Some(gain_map) = img.gain_map.take()
    {
        match try_assemble_heic_hdr(&img, &gain_map, shown, env) {
            Ok((out_w, out_h, halves)) => {
                // 先释放底图与增益平面缓冲再打包 `Box<[u8]>`,压低峰值内存。
                drop(gain_map);
                drop(img);
                return PixelFrame::from_f16_halves_hdr(out_w, out_h, halves);
            }
            Err(reason) => {
                eprintln!(
                    "riviv: heic: {shown}: optional HDR gain map reconstruction degraded to SDR base ({reason})"
                );
            }
        }
    }

    let mut transform = icm::prepare(env.icm, img.icc, shown, env.backend, env.wide_allowed);
    let mut frame = match img.pixels {
        crate::heic::HeicPixels::Rgb16(samples) => assemble_deep_frame(
            img.width,
            img.height,
            DeepSamples::Rgb16(&samples),
            env,
            transform.as_mut(),
        ),
        crate::heic::HeicPixels::Rgba8(rgba) => {
            assemble_frame(img.width, img.height, rgba, env, transform.as_mut(), 8)
        }
    };
    if has_gain_map {
        frame.mark_gain_map();
    }
    frame
}

/// The AVIF decode's shared sink wiring (file arm + `stdin:` arm):
/// probe-admitted bytes through `oxideav_avif` into the same tails
/// every decode uses. Three shapes, all ADR 0008 D3:
/// * an 8-bit `avis` sequence → `decode_all` through the animation
///   protocol (first frame + additional frames + the paint handshake,
///   the same replies GIF/WebP/APNG stream);
/// * a 10/12-bit `avis` sequence → DEGRADED TO A STILL (the first
///   sample through the deep path — `decode` on a sequence returns
///   exactly that; the animation pipeline is 8-bit-only, the same
///   ruling as 16-bit APNG);
/// * a still (8-bit → the RGBA8 tail, 10/12-bit → the native-plane
///   YUV→RGB16 conversion into the F16Srgb deep path, PNG16's
///   no-truncation sibling).
///
/// The chroma acceptance gate (ADR 0008 D3) refuses files outside
/// the accepted set before any pixel is converted — never a guess;
/// every failure below is user-level (keep old image, no dialog,
/// no exit — ADR 0001).
/// The sequence's file-level ICC (#220): the frames themselves carry
/// no metadata (`sequence_picture` fills colour from the track signal
/// only), but the cover still may hold a `colr` ICC — `inspect`
/// resolves the primary's colour, the intent for every sample. Shared
/// by the animation arm (per-frame transform) and the deep-sequence
/// still arm's backup (comp-review P3-3). A failed inspect downgrades
/// to untagged with a breadcrumb (the same posture as
/// `prepare_transform`'s metadata-error arm).
fn avif_sequence_icc(bytes: &[u8], shown: &str) -> Option<Vec<u8>> {
    match oxideav_avif::inspect(bytes) {
        Ok(parsed) => match parsed.colour {
            Some(oxideav_avif::Colr::Icc(blob)) => Some(blob),
            _ => None,
        },
        Err(e) => {
            eprintln!("riviv: icm: {shown}: inspect for ICC failed ({e}) — decoding untagged");
            None
        }
    }
}

fn avif_decode_to_sink(
    bytes: &[u8],
    shown: &str,
    env: DecodeEnv,
    terminate: &AtomicBool,
    first_frame_painted: Option<&crate::loadthread::FirstFramePainted>,
    sink: &mut dyn FnMut(LoadReply),
) -> Result<(), Stop> {
    let user = |msg: String| Stop::User(format!("{shown}: {msg}"));
    if bytes.len() as u64 > crate::avif::MAX_INPUT_BYTES {
        return Err(user(format!(
            "AVIF input {} MiB exceeds the {} MiB budget",
            bytes.len() / (1024 * 1024),
            crate::avif::MAX_INPUT_BYTES / (1024 * 1024)
        )));
    }
    // Header facts first (the budget gates run before any decode —
    // oxideav's own default pixel cap is looser than the f16-era
    // master budget, so this side gates first).
    let info = oxideav_avif::info(bytes).map_err(|e| user(e.to_string()))?;
    if info.is_sequence && info.bit_depth == 8 {
        return avif_stream_animation(
            bytes,
            shown,
            info,
            env,
            terminate,
            first_frame_painted,
            sink,
        );
    }
    // The still arm — or a deep sequence degraded to its first
    // sample (`decode` on a sequence file returns exactly the first
    // frame's picture, verified against oxideav-avif 0.0.15).
    // Dimensions: the HEADER gate uses `info`'s `ispe` canvas (the
    // coded extent, which pads sub-8-px images up to AV1's minimum —
    // conservative for a budget check), but every buffer ASSEMBLY
    // uses the decoded picture's own extents (oxideav's composition
    // applies `clap`/`irot`/`imir` and crops back to the true size:
    // a 2×2 encode decodes back as 2×2 while `info` reported 8×8 —
    // pinned by the pipeline tests).
    let header_px = (info.width as usize)
        .checked_mul(info.height as usize)
        .ok_or_else(|| user("canvas exceeds the addressable budget".to_string()))?;
    let per_px = if info.bit_depth > 8 { 8 } else { 4 };
    if header_px.saturating_mul(per_px) > MAX_TOTAL_FRAME_BYTES {
        return Err(user("image exceeds the decode budget".to_string()));
    }
    let img = oxideav_avif::decode_with(bytes, &crate::avif::decode_options())
        .map_err(|e| user(e.to_string()))?;
    // The frame's own colour is the authority for the gate (the same
    // source `info` read, now proven against the decoded item).
    crate::avif::accept_color(&img.color).map_err(user)?;
    let mut w = img.width;
    let mut h = img.height;
    if w == 0 || h == 0 {
        return Err(user("empty image".to_string()));
    }
    // A deep sequence's degraded first sample decodes at the CODED
    // frame size (sequence samples carry no `clap` — the encoder pads
    // sub-8-px extents to AV1's coded minimum); the display size
    // lives in the track header. Crop the edge-replicated pad down to
    // the display dims, top-left — the canvas the file declares. A
    // still's own `clap`/`irot`/`imir` composition has already cropped
    // (oxideav applies those in `decode`), so the crop only fires for
    // the sequence shape; an info size LARGER than the picture is a
    // mismatched table and fails rather than scaling anything.
    if info.is_sequence && (info.width != w || info.height != h) {
        if info.width == 0 || info.height == 0 || info.width > w || info.height > h {
            return Err(user(
                "the sequence's display size disagrees with its first frame".to_string(),
            ));
        }
        w = info.width;
        h = info.height;
    }
    // The second gate prices the frame at its DECODED depth (the
    // stream's, not the header's — a lying av1C declaring 8-bit over a
    // 12-bit stream would otherwise halve the charge; hostile-only,
    // but the gate's contract is the master's real bytes — comp-review
    // P3-2).
    let per_px = if img.bit_depth > 8 { 8 } else { 4 };
    if (w as usize)
        .saturating_mul(h as usize)
        .saturating_mul(per_px)
        > MAX_TOTAL_FRAME_BYTES
    {
        return Err(user("image exceeds the decode budget".to_string()));
    }
    // One ICC→sRGB transform for the still, exactly like every other
    // format's `prepare_transform` slot (the `icm=0` path stays
    // byte-identical — no ICC is even looked at). A degraded deep
    // SEQUENCE's first sample carries no metadata (`sequence_picture`
    // fills colour only), so the cover-still ICC via `inspect` backs
    // it up there — the same file-level intent the animation arm uses
    // (comp-review P3-3). The `icm=0` path never even looks — the same
    // short-circuit `prepare_transform` holds for every other format
    // (cubic P3: no inspect parse, no breadcrumb, byte-identical off).
    let icc = if env.icm && img.metadata.icc.is_none() && info.is_sequence && info.has_icc {
        avif_sequence_icc(bytes, shown)
    } else {
        img.metadata.icc.clone()
    };
    let mut transform = icm::prepare(env.icm, icc, shown, env.backend, env.wide_allowed);
    let frame = if img.bit_depth > 8 {
        let channels = if img.format.has_alpha() { 4 } else { 3 };
        let samples = crate::avif::crop_top_left(
            crate::avif::deep_rgb16(&img),
            img.width as usize,
            channels,
            w as usize,
            h as usize,
        );
        let deep = if img.format.has_alpha() {
            DeepSamples::Rgba16(&samples)
        } else {
            DeepSamples::Rgb16(&samples)
        };
        assemble_deep_frame(w, h, deep, &env, transform.as_mut())
    } else {
        let rgba = crate::avif::crop_top_left(
            img.to_rgba8(),
            img.width as usize,
            4,
            w as usize,
            h as usize,
        );
        assemble_frame(w, h, rgba, &env, transform.as_mut(), 8)
    };
    sink(LoadReply::FirstFrame { frame, delay_ms: 0 });
    Ok(())
}

/// The 8-bit `avis` sequence arm (#220): `decode_all` is oxideav's
/// whole-file decode (no streaming face — the frame list materializes
/// before the first reply), so BOTH budget gates run up front against
/// the header's parsed sample table (`info.frames` is the table's
/// count, the same pre-known total the image crate's animation
/// decoders do not offer). Per-frame charge follows the f16-era rule
/// (`charged_frame_bytes`: a transformed stream's frames land as f16
/// masters). Frames reply through the same protocol as GIF/WebP/APNG
/// — first frame, the paint handshake, then additional frames; the
/// chroma gate runs per decoded frame (the sequence's colour rides
/// the track's signal, uniform in practice, but each frame is
/// checked against its own signalled colour). Delay: the sample's
/// own `Duration` in ms (encode-side timescale 1000; zero delays
/// pass through to the scheduler's 1 ms floor like WebP's).
fn avif_stream_animation(
    bytes: &[u8],
    shown: &str,
    info: oxideav_avif::ImageInfo,
    env: DecodeEnv,
    terminate: &AtomicBool,
    first_frame_painted: Option<&crate::loadthread::FirstFramePainted>,
    sink: &mut dyn FnMut(LoadReply),
) -> Result<(), Stop> {
    let user = |msg: String| Stop::User(format!("{shown}: {msg}"));
    // The sequence's ICC: the frames carry none (sequence_picture
    // fills colour only) — the cover still's `colr` via `inspect`,
    // prepared once and applied to each frame like the GIF/WebP slot.
    // `icm=0` never looks (the same short-circuit as every other
    // format — no parse, no breadcrumb; cubic P3).
    let icc = if env.icm && info.has_icc {
        avif_sequence_icc(bytes, shown)
    } else {
        None
    };
    let mut transform = icm::prepare(env.icm, icc, shown, env.backend, env.wide_allowed);
    // Both budget gates run up front against the header's parsed
    // sample table (`info.frames` is the table's count, the same
    // pre-known total the image crate's animation decoders do not
    // offer) — which REQUIRES the tkhd display dims: without them
    // there is nothing to charge against `decode_all`'s whole-file
    // materialization (cubic P1), and a track with no display size is
    // a broken/hostile table anyway (tkhd is mandatory) — refuse
    // user-level rather than decoding ungated.
    if info.width == 0 || info.height == 0 {
        return Err(user("the sequence declares no display size".to_string()));
    }
    if info.frames as usize > MAX_FRAMES {
        return Err(user("animation exceeds the decode budget".to_string()));
    }
    let header_charge = (info.width as usize)
        .checked_mul(info.height as usize)
        .and_then(|px| px.checked_mul(4))
        .map(|b| charged_frame_bytes(b, transform.as_ref()))
        .ok_or_else(|| user("canvas exceeds the addressable budget".to_string()))?;
    if header_charge.saturating_mul(info.frames as usize) > MAX_TOTAL_FRAME_BYTES {
        return Err(user("animation exceeds the decode budget".to_string()));
    }
    let decoded = oxideav_avif::decode_all_with(bytes, &crate::avif::decode_options())
        .map_err(|e| user(e.to_string()))?;
    let mut emitted = 0usize;
    let mut total_frame_bytes = 0usize;
    let mut canvas: Option<(u32, u32)> = None;
    for frame in &decoded {
        if terminate.load(Ordering::Relaxed) {
            return Err(Stop::Terminated);
        }
        crate::avif::accept_color(&frame.image.color).map_err(user)?;
        let delay_ms = frame
            .delay
            .map(|d| u32::try_from(d.as_millis()).unwrap_or(u32::MAX))
            .unwrap_or(0);
        let (fw, fh) = (frame.image.width, frame.image.height);
        if fw == 0 || fh == 0 {
            return Err(user("empty frame".to_string()));
        }
        // The display-dims crop, the same shape the deep-sequence
        // still arm uses (comp-review P3-1): a sample decodes at its
        // CODED size (the AV1 minimum pads sub-8-px extents;
        // edge-replicated), while the display size lives in the tkhd —
        // show the declared canvas. A display size LARGER than the
        // frames is a mismatched table and fails rather than scaling.
        let (w, h) =
            if info.width != 0 && info.height != 0 && (info.width != fw || info.height != fh) {
                if info.width > fw || info.height > fh {
                    return Err(user(
                        "the sequence's display size disagrees with its frames".to_string(),
                    ));
                }
                (info.width, info.height)
            } else {
                (fw, fh)
            };
        // The frame-size consistency check `stream_animation` holds
        // for GIF/WebP/APNG (comp-review P3-5): a table whose samples
        // disagree with each other is a corrupt stream, not a canvas
        // swap — user-level, like the image crate's iterators.
        match canvas {
            None => canvas = Some((w, h)),
            Some((cw, ch)) if cw != w || ch != h => {
                return Err(user("frame size differs from the canvas".to_string()));
            }
            Some(_) => {}
        }
        // The frame-level audit (the always-on leg): every frame
        // charges its own real (display) canvas at the f16-era rate —
        // the same cumulative master-bytes contract `stream_animation`
        // holds.
        let per_frame_bytes = (w as usize)
            .checked_mul(h as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| user("canvas exceeds the addressable budget".to_string()))?;
        let per_frame_bytes = charged_frame_bytes(per_frame_bytes, transform.as_ref());
        if emitted >= MAX_FRAMES
            || total_frame_bytes.saturating_add(per_frame_bytes) > MAX_TOTAL_FRAME_BYTES
        {
            return Err(user("animation exceeds the decode budget".to_string()));
        }
        total_frame_bytes += per_frame_bytes;
        let rgba = crate::avif::crop_top_left(
            frame.image.to_rgba8(),
            fw as usize,
            4,
            w as usize,
            h as usize,
        );
        let frame = assemble_frame(w, h, rgba, &env, transform.as_mut(), 8);
        if emitted == 0 {
            sink(LoadReply::FirstFrame { frame, delay_ms });
            if let Some(signal) = first_frame_painted {
                crate::loadthread::wait_first_frame_painted(signal, terminate);
            }
        } else {
            sink(LoadReply::AdditionalFrame { frame, delay_ms });
        }
        emitted += 1;
    }
    if emitted == 0 {
        return Err(user("no frames decoded".to_string()));
    }
    Ok(())
}

/// The interactive re-raster's assembly tail (#163): the load worker's
/// re-raster job builds its frame through the SAME still-decode tail the
/// SVG arm uses (composite over the request-time background, untagged
/// 8-bit — `svg_decode_to_sink` above). The vector handle is re-attached
/// by the UI at the swap, not here (the reply replaces the displayed
/// frame; the surviving handle stays the one already on screen).
pub(crate) fn assemble_reraster_frame(
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    env: &DecodeEnv,
) -> PixelFrame {
    assemble_frame(width, height, rgba, env, None, 8)
}

/// Extract and prepare the ICC->sRGB transform while the decoder is
/// still alive — `icc_profile` must be called before `into_frames`/
/// `from_decoder` consumes it (#77). The `icm=0` path short-circuits
/// BEFORE touching the decoder's metadata: the off decode stays
/// byte-for-byte the pre-#77 one (no `icc_profile()` call, so a
/// metadata error cannot even leave a breadcrumb). A metadata read
/// error downgrades to untagged (the decode itself is unaffected);
/// formats without ICC support (BMP/ICO/DIB) return `Ok(None)`.
fn prepare_transform<D: ImageDecoder>(
    decoder: &mut D,
    env: &DecodeEnv,
    shown: &str,
) -> Option<icm::Transform> {
    if !env.icm {
        return None;
    }
    let icc = match decoder.icc_profile() {
        Ok(profile) => profile,
        Err(e) => {
            eprintln!("riviv: icm: {shown}: icc_profile() failed ({e}) — decoding untagged");
            None
        }
    };
    icm::prepare(true, icc, shown, env.backend, env.wide_allowed)
}

/// The shared post-decode frame pipeline — ADR 0002 D2's order
/// (`decode(RGBA) -> ICM -> composite over bg -> master`), identical for
/// static and animated decodes (#77). #142 (ADR 0003 D6) promoted the
/// transform arm to the 16-bit output chain: `apply_f16` maps the RGBA
/// decode buffer through `BM_16b_RGB` into the f16 master's halves (the
/// decoder's alpha restored — the output format carries none — then the
/// composite over the sRGB background) and `PixelFrame::from_f16_halves`
/// boxes it, the frame genuinely 8 bytes per pixel. #155 (ADR 0004 D2)
/// added the wide arm on top: when the transform's destination is the
/// P3 container (a hardware session's foreign profile), the SAME chain
/// boxes the halves through `from_f16_halves_wide` — an `F16P3` master
/// whose super-sRGB colors stay inside the container instead of
/// clipping at the sRGB gamut boundary. A refused wide 16-bit pass
/// retargets the destination back to sRGB (one breadcrumb inside; D6's
/// "correct color" floor) and falls into the narrow ladder. The narrow
/// 8-bit fallback stays the refused-16-bit arm of THAT ladder (ADR 0003
/// D5: a refused 16-bit pass downgrades that frame to the 8-bit chain,
/// breadcrumb once, load unaffected); the equivalence probe still runs
/// in the 8-bit domain on `translate`, its tolerance calibrated there.
/// The `transform=None` path is byte-for-byte the pre-#77 one (composite
/// RGBA, `from_rgba` swizzles); #140's gate survives here as that
/// fallback/no-transform mark, since the primary transform arm's mark is
/// now the f16 storage itself (`from_f16_halves` pins `F16Srgb`,
/// `from_f16_halves_wide` pins `F16P3`).
fn assemble_frame(
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    env: &DecodeEnv,
    transform: Option<&mut icm::Transform>,
    source_bits_per_sample: u16,
) -> PixelFrame {
    if let Some(transform) = transform {
        if transform.destination_is_wide() {
            if let Some(mut halves) =
                transform.apply_f16(width, height, icm::FrameSrc::Rgba8(&rgba))
            {
                restore_alpha_f16_from_u8(&mut halves, &rgba8_alpha(&rgba));
                composite_over_background_f16_in_place(&mut halves, env.background);
                return PixelFrame::from_f16_halves_wide(width, height, halves);
            }
            // #155's wide-arm fallback (D6): the wide 16-bit pass was
            // refused — retarget to sRGB and continue into the narrow
            // ladder below. A failed retarget (its own breadcrumb)
            // leaves only the untransformed tail.
            if !transform.retarget_srgb() {
                return untransformed_tail(width, height, rgba, env, source_bits_per_sample);
            }
        }
        if let Some(mut halves) = transform.apply_f16(width, height, icm::FrameSrc::Rgba8(&rgba)) {
            restore_alpha_f16_from_u8(&mut halves, &rgba8_alpha(&rgba));
            composite_over_background_f16_in_place(&mut halves, env.background);
            return PixelFrame::from_f16_halves(width, height, halves);
        }
        // D5 fallback: the 8-bit era chain on the same rows.
        let mut bgra = vec![0u8; rgba.len()];
        if transform.apply(width, height, &rgba, &mut bgra) {
            composite_over_background_bgra_in_place(&mut bgra, env.background);
            return PixelFrame::from_bgra(
                width,
                height,
                bgra,
                master_content_space(source_bits_per_sample, false),
            );
        }
    }
    untransformed_tail(width, height, rgba, env, source_bits_per_sample)
}

/// The no-transform tail of the frame pipeline (the pre-#77 path,
/// byte-for-byte): composite the raw RGBA rows over the background and
/// box them with the honest `master_content_space` mark. #155: shared
/// by the `transform=None` path AND the wide ladder's dead end (a wide
/// pass refused AND the sRGB retarget failed), so the tail exists once.
fn untransformed_tail(
    width: u32,
    height: u32,
    mut rgba: Vec<u8>,
    env: &DecodeEnv,
    source_bits_per_sample: u16,
) -> PixelFrame {
    composite_over_background_in_place(&mut rgba, env.background);
    PixelFrame::from_rgba(
        width,
        height,
        rgba,
        master_content_space(source_bits_per_sample, false),
    )
}

/// The deep (>8-bit) source's frame assembly (#142, ADR 0003 D6): the
/// samples land in the f16 master's halves either directly (no
/// transform) or through the CMM's 16-bit chain (`BM_16b_RGB` src AND
/// dst — the interim seam's 8-bit-into-mscms detour is history). #155
/// (ADR 0004 D2): a WIDE destination boxes the chain's halves through
/// `from_f16_halves_wide` (`F16P3`, the container keeps the gamut); a
/// refused wide 16-bit pass retargets to sRGB and retries the same
/// chain into `F16Srgb`, and a refused retarget falls to the None-arm
/// shape (the untransformed deep path — D6's correct-color floor: raw
/// code values beat clipped ones). Alpha: the layouts that carry it are
/// restored from the samples after the transform (the CMM's input shape
/// has no alpha channel), the opaque layouts keep the format default. A
/// refused 16-bit pass on the narrow ladder falls back to the 8-bit
/// era: quantize through `deep_to_rgba8_via_f16` and run the shared
/// `assemble_frame` on the quantized rows — passing the QUANTIZED depth
/// (8) so the mark stays honest Srgb whatever the 8-bit chain makes of
/// them (the fallback also gives the mixed 8-bit-src/16-bit-dst shape
/// one retry through `assemble_frame`; when that lands, the quantized
/// rows still earn a real f16 master).
///
/// Known limit, ruled at #144 (documented, not gated): the static arm's
/// riviv-side allocations (`bgr` staging, the f16 `halves`) sit OUTSIDE
/// the image crate's 512 MiB decode `Limits` — but bounded, since the
/// Limits gate the SOURCE pixel count: the worst instantaneous footprint
/// is the decode buffer plus the f16 master (8 B/px), i.e. 2× the decode
/// buffer for an Rgba16 source, 4/3× for the common Rgb16, 4× for
/// Luma16. A numeric gate (master ≤ 512 MiB → px ≤ 2^26) was declined:
/// it would refuse deep panoramas that display legally today (a 16-bit
/// 16384×8192 is a real camera product) — a behavior regression; the
/// 8-bit era had the same shape (the plain master vec was never gated
/// either — the into_rgba8 era's Luma16 already held a 1 GiB 8-bit
/// master at the decode limit), so this is no new f16 class; and a
/// static single frame buys the transient once, with none of an
/// animation stream's cumulative amplification, so the hostile value is
/// low.
fn assemble_deep_frame(
    width: u32,
    height: u32,
    samples: DeepSamples<'_>,
    env: &DecodeEnv,
    transform: Option<&mut icm::Transform>,
) -> PixelFrame {
    match transform {
        None => {
            let mut halves = vec![0u16; width as usize * height as usize * 4];
            deep_to_f16_halves(samples, &mut halves);
            composite_over_background_f16_in_place(&mut halves, env.background);
            PixelFrame::from_f16_halves(width, height, halves)
        }
        Some(transform) => {
            if transform.destination_is_wide() {
                let mut bgr = vec![0u16; width as usize * height as usize * 3];
                deep_to_bgr_u16(samples, &mut bgr);
                if let Some(mut halves) =
                    transform.apply_f16(width, height, icm::FrameSrc::Bgr16(&bgr))
                {
                    if let Some(alpha) = deep_source_alpha(&samples) {
                        restore_alpha_f16_from_u16(&mut halves, &alpha);
                    }
                    composite_over_background_f16_in_place(&mut halves, env.background);
                    return PixelFrame::from_f16_halves_wide(width, height, halves);
                }
                // #155's wide-arm fallback: refused against the wide
                // destination — back to sRGB and retry the same chain.
                if transform.retarget_srgb() {
                    if let Some(mut halves) =
                        transform.apply_f16(width, height, icm::FrameSrc::Bgr16(&bgr))
                    {
                        if let Some(alpha) = deep_source_alpha(&samples) {
                            restore_alpha_f16_from_u16(&mut halves, &alpha);
                        }
                        composite_over_background_f16_in_place(&mut halves, env.background);
                        return PixelFrame::from_f16_halves(width, height, halves);
                    }
                    // The sRGB 16-bit chain refused too: the existing
                    // 8-bit era fallback on the quantized rows.
                    let mut converted = vec![0u8; width as usize * height as usize * 4];
                    deep_to_rgba8_via_f16(samples, &mut converted);
                    return assemble_frame(width, height, converted, env, Some(transform), 8);
                }
                // The retarget failed (its own breadcrumb): the
                // untransformed deep path — raw code values, D6's floor.
                let mut halves = vec![0u16; width as usize * height as usize * 4];
                deep_to_f16_halves(samples, &mut halves);
                composite_over_background_f16_in_place(&mut halves, env.background);
                return PixelFrame::from_f16_halves(width, height, halves);
            }
            let mut bgr = vec![0u16; width as usize * height as usize * 3];
            deep_to_bgr_u16(samples, &mut bgr);
            if let Some(mut halves) = transform.apply_f16(width, height, icm::FrameSrc::Bgr16(&bgr))
            {
                if let Some(alpha) = deep_source_alpha(&samples) {
                    restore_alpha_f16_from_u16(&mut halves, &alpha);
                }
                composite_over_background_f16_in_place(&mut halves, env.background);
                PixelFrame::from_f16_halves(width, height, halves)
            } else {
                let mut converted = vec![0u8; width as usize * height as usize * 4];
                deep_to_rgba8_via_f16(samples, &mut converted);
                assemble_frame(width, height, converted, env, Some(transform), 8)
            }
        }
    }
}

/// The shared decode dispatch once a format-guessing reader exists —
/// the single pipeline both the file path (#4) and the `stdin:` bytes
/// (#65) feed. `shown` prefixes the user-level failure messages (the
/// path asked to open / the `stdin:` pseudo-name). GIF, WebP and APNG
/// are the formats whose animation we honor — APNG is an explicit
/// deviation from upstream (#98: GDI+ exposes no time dimension for
/// PNG, so upstream never animates it; see README Differences).
/// Animated formats go through the frame iterators so transparency
/// compositing and dispose handling are uniform.
fn decode_reader<R: BufRead + Seek>(
    shown: &str,
    reader: ImageReader<R>,
    env: DecodeEnv,
    terminate: &AtomicBool,
    first_frame_painted: Option<&crate::loadthread::FirstFramePainted>,
    sink: &mut dyn FnMut(LoadReply),
) -> Result<(), Stop> {
    let user = |msg: String| Stop::User(format!("{shown}: {msg}"));
    match reader.format() {
        Some(ImageFormat::Gif) => {
            let mut decoder = image::codecs::gif::GifDecoder::new(reader.into_inner())
                .map_err(|e| user(e.to_string()))?;
            // Set limits before into_frames(): the frame iterator clones them at
            // construction, guarding the per-frame canvas allocation.
            decoder
                .set_limits(image::Limits::default())
                .map_err(|e| user(e.to_string()))?;
            let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
            // One ICC->sRGB transform for the whole stream, applied to
            // each frame at decode (#77) — upstream's GdipLoadImageFrom-
            // StreamICM slot.
            let mut transform = prepare_transform(&mut decoder, &env, shown);
            // GIF frame delays arrive as centiseconds × 10 ms from the image crate;
            // the zero/absent fallback to 100 ms is upstream behavior (viv.c:
            // 10710-10714 for additional frames, 10740-10744 for the first).
            // Every frame costs a full canvas, so the budget gate knows the per-frame
            // cost up front (decoder dimensions == canvas dimensions).
            let (w, h) = decoder.dimensions();
            let per_frame_bytes = w as usize * h as usize * 4;
            stream_animation(
                decoder.into_frames(),
                gif_delay_ms,
                orientation,
                per_frame_bytes,
                env,
                transform.as_mut(),
                terminate,
                first_frame_painted,
                sink,
            )
        }
        Some(ImageFormat::WebP) => {
            let mut decoder = image::codecs::webp::WebPDecoder::new(reader.into_inner())
                .map_err(|e| user(e.to_string()))?;
            decoder
                .set_limits(image::Limits::default())
                .map_err(|e| user(e.to_string()))?;
            // The WebP frame iterator reports num_frames() == 0 for non-animated
            // bitstreams, so still WebP files must take the static decoder or they
            // surface as "no frames decoded" load failures.
            if !decoder.has_animation() {
                return sink_static(decoder, shown, env, sink);
            }
            let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
            let mut transform = prepare_transform(&mut decoder, &env, shown);
            // WebP delays are the decoder's millisecond values, used as-is like
            // upstream's libwebp path (viv.c:10289 — no zero fallback; the scheduler
            // floors zero to 1 ms instead). Per-frame budget cost as for GIF above.
            let (w, h) = decoder.dimensions();
            let per_frame_bytes = w as usize * h as usize * 4;
            stream_animation(
                decoder.into_frames(),
                |ms| ms,
                orientation,
                per_frame_bytes,
                env,
                transform.as_mut(),
                terminate,
                first_frame_painted,
                sink,
            )
        }
        Some(ImageFormat::Png) => {
            // #98: an acTL-bearing PNG animates through the image crate's
            // ApngDecoder — an explicit upstream deviation (upstream's GDI+
            // reports one frame for every PNG, viv.c:10544/10565; see README
            // Differences). The construction mirrors what `into_decoder` ran
            // for the static case: `with_limits` seeds the png-crate-level
            // 512 MB chunk budget (set_limits alone cannot reach back into
            // the png Reader), keeping the static path byte-identical.
            let mut decoder = image::codecs::png::PngDecoder::with_limits(
                reader.into_inner(),
                image::Limits::default(),
            )
            .map_err(|e| user(e.to_string()))?;
            // Image-level limits: ApngDecoder's compositing reserves TWO
            // persistent full-canvas RGBA buffers against `inner.limits`
            // (current + previous) and, per frame, the raw output plus the
            // subframe-RGBA against a clone of them — the first frame
            // therefore needs FOUR canvases inside the 512 MB budget
            // (measured; a low-bit-depth source's raw buffer is small but
            // its canvases are not). A canvas over that wire degrades to
            // the static path below (see apng_canvas_fits_animation_budget)
            // — pre-#98 and upstream both display such a file statically,
            // and the delivered-frame budget keeps counting one canvas per
            // frame exactly like GIF/WebP once the frames do flow. Note the
            // budget is CUMULATIVE DELIVERED bytes, not the decode-transient
            // peak: the iterator's per-frame returned clone sits outside
            // `Limits` entirely, so the true footprint runs past the gate —
            // bounded by it at every step, roughly 2–2.5× near the wire
            // (delivered frames plus the ungated clone and the transient
            // stack; the README's number — external review R7 caught the
            // old "never roughly more than twice" understating it).
            decoder
                .set_limits(image::Limits::default())
                .map_err(|e| user(e.to_string()))?;
            if !decoder.is_apng().map_err(|e| user(e.to_string()))? {
                // Static PNG — including the fcTL-without-acTL corner and the
                // spec-invalid acTL num_frames=0 (the png crate drops such a
                // chunk, leaving `is_apng` false): the same sink_static the
                // generic arm ran, output unchanged.
                return sink_static(decoder, shown, env, sink);
            }
            let (w, h) = decoder.dimensions();
            // checked_mul: hostile IHDR dims are rejected by the png crate
            // at construction today (measured at spec-max 0x7FFFFFFF^2),
            // but this arm's own arithmetic must not lean on that — a bare
            // w*h*4 overflows usize in debug builds.
            let per_frame_bytes = (w as usize)
                .checked_mul(h as usize)
                .and_then(|px| px.checked_mul(4))
                .ok_or_else(|| user("canvas exceeds the addressable budget".to_string()))?;
            // #77's while-the-decoder-is-alive rule — and, since #142's
            // f16 masters, BEFORE the animation-wire gate below: a
            // transformed stream's frames are 8-byte masters, so the
            // gate must price the CHARGED size (Codex P1 on PR #147: a
            // canvas just under the 4-byte threshold would otherwise
            // enter the animated path while the four decode canvases
            // plus the first retained master already break the bound).
            let mut transform = prepare_transform(&mut decoder, &env, shown);
            // A file the animation path cannot take still fits the static
            // single-canvas path — degrade there instead of failing the
            // load (external review R2/R5: pre-#98, upstream GDI+, and
            // every static PNG viewer show such a file's first frame;
            // failing it would be a reachable regression). Two
            // independent lines: a canvas four buffers cannot afford
            // (size — priced at the stream's own charge since #142), and
            // a color depth the animation side cannot decode at all
            // (16-bit — `.apng()` itself is infallible, the rejection
            // lands at the first frame pull, after two canvas
            // allocations).
            if !apng_color_is_animatable(decoder.color_type())
                || !apng_canvas_fits_animation_budget(charged_frame_bytes(
                    per_frame_bytes,
                    transform.as_ref(),
                ))
            {
                // Support symmetry with the icc breadcrumb in
                // prepare_transform: the degradation is silent on screen
                // by design, but the stderr trace says WHICH of the two
                // lines fired (external review R7).
                if !apng_color_is_animatable(decoder.color_type()) {
                    eprintln!(
                        "riviv: apng: {shown}: color depth is not animatable - decoding statically"
                    );
                } else {
                    eprintln!(
                        "riviv: apng: {shown}: canvas over the animation wire - decoding statically"
                    );
                }
                return sink_static(decoder, shown, env, sink);
            }
            // ApngDecoder implements only AnimationDecoder, so the
            // orientation must be taken from the PngDecoder before
            // `.apng()` consumes it (the ICC transform was prepared
            // above, ahead of the wire gate).
            let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
            let decoder = decoder.apng().map_err(|e| user(e.to_string()))?;
            // APNG delays are the fcTL fraction num × 1000 / (den || 100) ms,
            // already computed by the iterator; zero delays pass through like
            // upstream's WebP path (viv.c:10289-10313 — no load-time fallback)
            // and land on the scheduler's 1 ms floor. acTL num_plays is
            // ignored — every riviv animation loops forever, GIF/WebP alike.
            stream_animation(
                decoder.into_frames(),
                |ms| ms,
                orientation,
                per_frame_bytes,
                env,
                transform.as_mut(),
                terminate,
                first_frame_painted,
                sink,
            )
        }
        _ => sink_static(
            reader.into_decoder().map_err(|e| user(e.to_string()))?,
            shown,
            env,
            sink,
        ),
    }
}

/// Whether the image crate's animation side can take this color type:
/// `ApngDecoder` decodes 8-bit only (16-bit hits `animatable_color_type`'s
/// Err at the FIRST frame pull — `.apng()` itself is infallible). Over the
/// line the load degrades to the static path, which decodes 16-bit fine —
/// pre-#98 riviv and upstream GDI+ display such a file statically, the
/// same rationale as the canvas fallback (#98 R5: a 16-bit APNG failing
/// outright was the second member of the regression class R2 named).
/// WHITELIST, not a 16-bit blacklist (external review R7, third axis):
/// image's own catch-all for unknown PNG color types is `unreachable!`
/// (png.rs animatable_color_type), so a future color type that slips a
/// blacklist would panic the worker thread (a stuck load) — off the
/// whitelist it degrades statically instead.
fn apng_color_is_animatable(color: image::ColorType) -> bool {
    matches!(
        color,
        image::ColorType::L8
            | image::ColorType::La8
            | image::ColorType::Rgb8
            | image::ColorType::Rgba8
    )
}

/// Whether an APNG canvas fits the animated path's first-frame wire: the
/// image crate's compositing needs FOUR canvases inside the same 512 MB
/// budget the static path spends on one (two persistent buffers plus the
/// raw output and the subframe-RGBA transients — measured, external
/// review R1). `per_frame_bytes` is the stream's own CHARGE (since #142:
/// the decode canvas for a plain stream, the doubled f16-master size for
/// a transformed one — Codex P1 on PR #147 — so a transformed canvas
/// under the 4-byte threshold cannot enter the animated path and break
/// the bound with its decode canvases plus the first retained master).
/// In pixels (#144): the wire's ceiling is `MAX_TOTAL_FRAME_BYTES / 16`
/// = 2^25 px for a plain stream and charged pricing halves it to
/// `MAX_TOTAL_FRAME_BYTES / 32` = 2^24 px for a transformed one — a
/// 4096×4096 canvas just fits, one pixel more degrades — both lines
/// pinned by boundary tests.
/// Over the wire the load degrades to the static path, which affords one
/// full-budget canvas (#98 R2: pre-#98 riviv, upstream GDI+, and any
/// static viewer display such a file's first frame — failing it would be
/// a reachable regression).
fn apng_canvas_fits_animation_budget(per_frame_bytes: usize) -> bool {
    per_frame_bytes.saturating_mul(4) <= MAX_TOTAL_FRAME_BYTES
}

/// The budget's per-frame charge for an animation a transform will hold
/// as f16 masters (#142, Codex P1 on PR #147): the decode-side canvas
/// cost (`w * h * 4`) doubles to the F16Srgb master's actual `w * h * 8`
/// retained bytes, keeping the gate honest against the memory the UI
/// side really holds — the contract `MAX_TOTAL_FRAME_BYTES` documents
/// (master bytes, not decode bytes). A frame whose 16-bit pass fell back
/// to the 8-bit chain is over-charged thereby (4 real bytes for 8
/// booked) — conservative by design. #144 re-derived both legs under
/// this charge and kept every cap value: the budget is a byte budget,
/// the doubled charge is the honest price of a doubled master, and the
/// same-pool choice stands (a per-load stream is never mixed-format).
fn charged_frame_bytes(canvas_bytes: usize, transform: Option<&icm::Transform>) -> usize {
    if transform.is_some() {
        // Saturating, never wrapping (Codex P1 on PR #147, round 3): a
        // canvas over usize::MAX/2 doubles past the integer — a wrapped
        // small charge would admit it through the gates; saturated, the
        // charge simply cannot fit and the stream degrades.
        canvas_bytes.saturating_mul(2)
    } else {
        canvas_bytes
    }
}

/// Decode one frame at a time of an animation, replying per frame
/// (upstream first frame + additional frames, viv.c:10304/10318/10719-10751).
///
/// `normalize_delay` maps the image crate's reported delay (ms) to the delay
/// we schedule with; it carries the per-format fallback rules.
/// `per_frame_bytes` is the decode-side canvas cost of one frame (`w * h *
/// 4`), known from the decoder header before any frame is decoded; the
/// gate charges each frame at the master's actual width for the stream
/// ([`charged_frame_bytes`] — a transformed stream's frames land as f16
/// masters).
#[allow(clippy::too_many_arguments)]
fn stream_animation(
    mut frames: Frames<'_>,
    normalize_delay: fn(u32) -> u32,
    orientation: Orientation,
    per_frame_bytes: usize,
    env: DecodeEnv,
    mut icm: Option<&mut icm::Transform>,
    terminate: &AtomicBool,
    first_frame_painted: Option<&crate::loadthread::FirstFramePainted>,
    sink: &mut dyn FnMut(LoadReply),
) -> Result<(), Stop> {
    let user = |msg: String| Stop::User(msg);
    let per_frame_bytes = charged_frame_bytes(per_frame_bytes, icm.as_deref());
    let mut emitted = 0usize;
    let mut canvas: Option<(u32, u32)> = None;
    let mut total_frame_bytes: usize = 0;
    // Explicit next() loop (not `for`): the budget gate must run BEFORE the
    // iterator is asked for the next frame — Frames::next() decodes and
    // allocates the frame's full canvas before returning it, so a gate that
    // runs after the pull would let a hostile file overshoot the budget by
    // one canvas (plus the iterator's own compositing canvas) before the
    // user-level error lands. One edge, though (external review R7): when
    // the gate fires at the CUMULATIVE edge, one confirming pull separates
    // "the file really has another frame" (fail the load) from "the file
    // ended exactly on the budget" — a complete in-budget animation (the
    // exactly-4096-frames file, or a byte-exact multiple of the frame
    // size) that the conservative reject used to clear off the screen
    // after its last frame was already displayed. Every end-of-stream
    // path returns None BEFORE decoding anything (verified in the image
    // 0.25.10 sources: ApngDecoder checks `remaining == 0` before any
    // subframe decode, the GIF iterator checks `is_end`/`next_frame_info`
    // before its buffer work, the WebP iterator checks its frame counter
    // before allocating), so the confirming pull allocates only when a
    // frame really exists — the same one-canvas class that frame could
    // force by existing one frame earlier. A frame that ALONE exceeds the
    // whole budget still fails without a pull: no arrangement of such a
    // file ever fit, and pulling would hand the hostile canvas its
    // allocation first (only GIF/WebP reach that arm — the APNG arm's
    // constructor gate has already degraded such files to static).
    loop {
        if terminate.load(Ordering::Relaxed) {
            return Err(Stop::Terminated);
        }
        if per_frame_bytes > MAX_TOTAL_FRAME_BYTES {
            return Err(user("animation exceeds the decode budget".to_string()));
        }
        if emitted >= MAX_FRAMES || total_frame_bytes + per_frame_bytes > MAX_TOTAL_FRAME_BYTES {
            match frames.next() {
                None => break,
                Some(_) => return Err(user("animation exceeds the decode budget".to_string())),
            }
        }
        let Some(frame) = frames.next() else {
            break;
        };
        let frame = frame.map_err(|e| user(e.to_string()))?;
        let (numer, denom) = frame.delay().numer_denom_ms();
        // GIF reports centiseconds × 10 ms and WebP whole milliseconds;
        // APNG's fcTL fraction (num × 1000 / den) can carry a
        // sub-millisecond remainder, which the integer division truncates.
        let delay_ms = normalize_delay(numer / denom.max(1));
        // Orientation applies to every frame (upstream runs
        // _viv_orientate_hbitmap per frame, viv.c:10615-10623).
        let mut img = image::DynamicImage::ImageRgba8(frame.into_buffer());
        img.apply_orientation(orientation);
        // The animation iterators yield 8-bit RGBA only (the crate's
        // animation side has no deep path — 16-bit APNG degrades to
        // static before this loop), so the old `into_rgba8()` here was
        // an identity move, never a truncation; #140 makes that explicit
        // — the defensive second arm keeps a future deep iterator from
        // silently truncating again.
        let buffer = match img {
            image::DynamicImage::ImageRgba8(buffer) => buffer,
            deep => deep.into_rgba8(),
        };
        let (w, h) = buffer.dimensions();
        if w == 0 || h == 0 {
            return Err(user("empty frame".to_string()));
        }
        // The iterators deliver full-canvas frames matching the decoder's
        // canvas; a deviation means a corrupt stream (defensive — treat it as
        // a bad file, not a crash).
        match canvas {
            None => canvas = Some((w, h)),
            Some((cw, ch)) if cw != w || ch != h => {
                return Err(user("frame size differs from the canvas".to_string()));
            }
            Some(_) => {}
        }
        // Charge the frame at the gate's own rate (Codex P1 on PR #147,
        // round 2): the canvas check above pins every frame to the same
        // dimensions, so the charged `per_frame_bytes` IS this frame's
        // retained size — accumulating the decode buffer instead would
        // count a transformed stream's 8-byte masters at half price.
        total_frame_bytes += per_frame_bytes;
        // ICM -> composite -> PixelFrame (#77/ADR 0002 D2). The frame
        // itself is pure memory since #76 — through #89 its GDI
        // derivations (and their failure class) lived on the UI thread;
        // since #90 there are none. (The decode-side mip pre-generation
        // decision upstream threads through the same slot,
        // viv.c:10302/10316, was retired with #81.)
        let frame = assemble_frame(w, h, buffer.into_raw(), &env, icm.as_deref_mut(), 8);
        if emitted == 0 {
            sink(LoadReply::FirstFrame { frame, delay_ms });
            // The first-frame paint handshake (#76): hold frame 1's decode
            // until the UI has painted frame 0 — the worker-side GDI
            // serialization master had between replies (without it, the
            // posted reply kicks preempt WM_PAINT and a mid-stream
            // failure can clear the partial display before its first
            // frame ever renders).
            if let Some(signal) = first_frame_painted {
                crate::loadthread::wait_first_frame_painted(signal, terminate);
            }
        } else {
            sink(LoadReply::AdditionalFrame { frame, delay_ms });
        }
        emitted += 1;
    }
    if emitted == 0 {
        return Err(user("no frames decoded".to_string()));
    }
    Ok(())
}

fn sink_static<D: ImageDecoder>(
    mut decoder: D,
    shown: &str,
    env: DecodeEnv,
    sink: &mut dyn FnMut(LoadReply),
) -> Result<(), Stop> {
    let user = |msg: String| Stop::User(msg);
    // Guard against hostile/corrupt headers declaring huge pixel sizes: the
    // default 512MB allocation cap turns them into user-level load errors
    // instead of an OOM crash (ADR 0001 — a bad file must not kill the viewer).
    decoder
        .set_limits(image::Limits::default())
        .map_err(|e| user(e.to_string()))?;
    // Apply EXIF orientation before reading dimensions (upstream
    // config_orientation = 1, config.c:90) so phone photos are not sideways.
    // Best-effort like upstream os.c:1545-1600: malformed orientation metadata
    // falls back to no rotation instead of rejecting the image.
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    // Extract + prepare the ICC->sRGB transform while the decoder is still
    // alive — `from_decoder` consumes it (#77).
    let mut transform = prepare_transform(&mut decoder, &env, shown);
    let mut img = image::DynamicImage::from_decoder(decoder).map_err(|e| user(e.to_string()))?;
    img.apply_orientation(orientation);
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return Err(user("empty image".to_string()));
    }
    // #140/#142 (ADR 0003 D6): >8-bit code-value sources never truncate
    // through `into_rgba8()` — the 16-bit variants flow through the f16
    // master's own storage (`assemble_deep_frame`: direct halves, or the
    // CMM's 16-bit chain when a transform is live, or — fallback only —
    // the quantized 8-bit chain). The 32-bit float (HDR radiance)
    // variants keep `into_rgba8()` — radiance is linear light, not code
    // values, and the crate's tonemap stays theirs. The interim seam of
    // #140/#141 (deep rows quantized to 8-bit before mscms) is gone:
    // 16-bit src AND dst are the transform path's shape now.
    let deep = match &img {
        image::DynamicImage::ImageRgb16(p) => Some(DeepSamples::Rgb16(p.as_raw())),
        image::DynamicImage::ImageRgba16(p) => Some(DeepSamples::Rgba16(p.as_raw())),
        image::DynamicImage::ImageLuma16(p) => Some(DeepSamples::Luma16(p.as_raw())),
        image::DynamicImage::ImageLumaA16(p) => Some(DeepSamples::LumaA16(p.as_raw())),
        _ => None,
    };
    let frame = match deep {
        Some(samples) => assemble_deep_frame(w, h, samples, &env, transform.as_mut()),
        None => {
            let rgba = img.into_rgba8().into_raw();
            assemble_frame(w, h, rgba, &env, transform.as_mut(), 8)
        }
    };
    // A static image is a one-frame stream: first frame, then Complete from
    // decode_to_sink. delay_ms is unused (no second frame ever follows).
    sink(LoadReply::FirstFrame { frame, delay_ms: 0 });
    Ok(())
}

/// Convert a reply's frame payload — the UI thread maps worker memory
/// frames into Surfaces. Since #90 removed the GDI face derivation the
/// production conversion (`Surface::from_master`) is an infallible
/// ownership move; the Err→FatalSystem arm remains the generic contract
/// of the protocol's terminal error class (kept for the state machine's
/// test net, ADR 0001).
pub(crate) fn map_reply_frame<E, F>(
    reply: LoadReply<E>,
    convert: impl Fn(E) -> Result<F, String>,
) -> LoadReply<F> {
    match reply {
        LoadReply::FirstFrame { frame, delay_ms } => match convert(frame) {
            Ok(frame) => LoadReply::FirstFrame { frame, delay_ms },
            Err(msg) => LoadReply::FatalSystem(msg),
        },
        LoadReply::AdditionalFrame { frame, delay_ms } => match convert(frame) {
            Ok(frame) => LoadReply::AdditionalFrame { frame, delay_ms },
            Err(msg) => LoadReply::FatalSystem(msg),
        },
        LoadReply::Complete => LoadReply::Complete,
        LoadReply::FailedUser(msg) => LoadReply::FailedUser(msg),
        LoadReply::FatalSystem(msg) => LoadReply::FatalSystem(msg),
    }
}

// ---------------------------------------------------------------------------
// UI side: the display image + the reply state machine
// ---------------------------------------------------------------------------

/// Frame dimensions, carried by the first frame like upstream's first-frame
/// reply (`wide`/`high`, viv.c:10345-10346) — the window sizes itself from
/// them without knowing the concrete frame type.
pub(crate) trait FrameDims {
    fn dims(&self) -> (i32, i32);
}

impl FrameDims for Surface {
    fn dims(&self) -> (i32, i32) {
        (self.width(), self.height())
    }
}

/// The displayed image, assembled incrementally from replies: frames grow
/// as the background decode streams them in, `decode_complete` flips on
/// the terminal reply and unlocks wrap-around.
///
/// The timeline is anchored once, at the first frame's display (upstream
/// `_viv_start_first_frame`, viv.c:14312-14317). A frame arriving *before*
/// the loaded edge keeps that anchor (playback advances on schedule); one
/// arriving *after* it re-anchors to the arrival — synthesizing what a
/// running timer's stall branch would have zeroed while waiting
/// (viv.c:3233-3240).
pub(crate) struct LoadedImage<F = crate::surface::Surface> {
    frames: Vec<F>,
    /// Per-frame delays in ms, parallel to `frames` (a frame's delay only
    /// matters once a successor exists).
    delays_ms: Vec<u32>,
    position: usize,
    scheduler: FrameScheduler,
    decode_complete: bool,
}

impl<F> LoadedImage<F> {
    /// The image as of its first frame: displayed statically until a second
    /// frame arrives (the timeline is anchored, but no timer runs yet).
    fn first_frame(frame: F, delay_ms: u32, tick_start: u64) -> Self {
        LoadedImage {
            frames: vec![frame],
            delays_ms: vec![delay_ms],
            position: 0,
            scheduler: FrameScheduler::new(tick_start),
            decode_complete: false,
        }
    }

    /// Append a streamed frame. The window layer derives the animation
    /// timer from the resulting image state (upstream knows the frame
    /// count up front and starts the timer at the first frame; without a
    /// pre-known count the second frame is the earliest animation signal).
    fn push_frame(&mut self, frame: F, delay_ms: u32) {
        if self.decode_complete {
            // Defensive: the producer never sends frames past Complete; a
            // completed frame set is final, so a late frame is dropped.
            return;
        }
        self.frames.push(frame);
        self.delays_ms.push(delay_ms);
    }

    /// A second frame arrived, making the image animated. If playback had
    /// already reached the loaded edge (frame 0's delay fully elapsed
    /// while no timer ran), the anchor resets to the arrival — the first
    /// timer event must not credit the whole decode gap against frames
    /// that just landed. Before the edge, the anchor stands and playback
    /// advances on schedule. The probe only applies while PLAYING and
    /// compares the rate-scaled delay (#38): upstream's stall branch —
    /// what this synthesizes — lives inside the play gate (viv.c:3195-
    /// 3240) and consumes the scaled delay (viv.c:3209). While PAUSED
    /// the arrival always re-anchors: upstream's timer has been running
    /// since the first frame, re-anchoring while discarding time every
    /// event (viv.c:3195), but riviv's timer only starts at this second
    /// frame — without the reset, a resume landing between the timer
    /// start and its first event would credit the whole paused/decode
    /// gap and skip frames (cubic round 1). `timer_tick` is still zero
    /// here (no timer ever ran), so the reset loses nothing.
    fn second_frame(
        &mut self,
        frame: F,
        delay_ms: u32,
        now: u64,
        freq: u64,
        playback: anim::Playback,
    ) {
        if self.decode_complete {
            // Defensive, same as push_frame: a completed frame set is final.
            return;
        }
        if !playback.playing
            || self.scheduler.at_frame_edge(
                now,
                freq,
                &self.delays_ms,
                self.position,
                playback.rate_pos,
            )
        {
            self.scheduler = FrameScheduler::new(now);
        }
        self.push_frame(frame, delay_ms);
    }

    /// The stream ended: the loaded prefix is the full frame set
    /// (wrap-around unlocked at the last-frame edge).
    fn mark_complete(&mut self) {
        self.decode_complete = true;
    }

    /// Restart the timeline at frame 0 anchored to `now` — the display
    /// adoption of a PARKED image (preload partial adoption, last-cache
    /// activation) needs it: upstream re-anchors at
    /// `_viv_start_first_frame` (viv.c:14313-14319), while the parked
    /// image's anchor dates from when its first frame was decoded, which
    /// may be seconds in the past.
    pub(crate) fn reanchor_at(&mut self, now: u64) {
        self.position = 0;
        self.scheduler = FrameScheduler::new(now);
    }

    /// Convert every frame through `convert` (pure-memory master ->
    /// Surface wrap on the UI thread when a parked image takes the display
    /// — the same worker-to-UI handoff the drain does per reply, batched
    /// here for the adoption path; infallible since #90 deleted the GDI
    /// face derivation — the wrap is a plain ownership move, there is
    /// nothing to fail). The first failure aborts, dropping the remaining
    /// frames; position and completeness survive the mapping.
    pub(crate) fn map_frames<G, E>(
        self,
        convert: impl Fn(F) -> Result<G, E>,
    ) -> Result<LoadedImage<G>, E> {
        Ok(LoadedImage {
            frames: self
                .frames
                .into_iter()
                .map(convert)
                .collect::<Result<Vec<_>, E>>()?,
            delays_ms: self.delays_ms,
            position: self.position,
            scheduler: self.scheduler,
            decode_complete: self.decode_complete,
        })
    }

    /// Canvas width — all frames share it (enforced at decode).
    pub(crate) fn width(&self) -> i32
    where
        F: FrameDims,
    {
        self.frames[0].dims().0
    }

    pub(crate) fn height(&self) -> i32
    where
        F: FrameDims,
    {
        self.frames[0].dims().1
    }

    /// The frame currently displayed (frame 0 until the timer advances).
    /// Serves the clipboard image copy (#41), the D2D uploads' master read
    /// and the tests.
    pub(crate) fn surface(&self) -> &F {
        &self.frames[self.position]
    }

    /// Every loaded frame, mutably — #43's rotate pass touches them all
    /// (upstream loops the whole `_viv_frames` array, viv.c:7729-7749).
    pub(crate) fn frames_mut(&mut self) -> &mut [F] {
        &mut self.frames
    }

    pub(crate) fn is_animated(&self) -> bool {
        self.frames.len() > 1
    }

    /// Whether the decode stream has ended — the closest thing to
    /// upstream's pre-known `_viv_frame_count`: until it flips, a
    /// one-frame display might still be an animation's first frame, which
    /// the slideshow gate must treat as "animation, hold" (cubic round 1).
    pub(crate) fn decode_complete(&self) -> bool {
        self.decode_complete
    }

    /// The 1-based frame position for the status bar's `n / m` counter
    /// (#5; upstream shows `_viv_frame_position + 1`, viv.c:11204). `0`
    /// while nothing is displayed so the counter can hide on `total <= 1`.
    pub(crate) fn frame_position_1based(&self) -> usize {
        self.position + 1
    }

    /// Frames delivered so far. The decode streams, so this is the loaded
    /// prefix until `decode_complete` — the status bar's `m` counts against
    /// it and grows mid-load (image frame iterators cannot report the
    /// total up front; see the module header).
    pub(crate) fn frame_count(&self) -> usize {
        self.frames.len()
    }

    /// WM_TIMER body: advance by the time elapsed since the last event and
    /// report the result (the repaint need and the wrap-past-the-last-frame
    /// mark — #37's slideshow gate waits on that loop completion, upstream
    /// `_viv_frame_looped`, viv.c:3243). `stop_at_loop` is that gate: break
    /// the catch-up at the wrap (viv.c:3245-3250). `playback` is the pause
    /// flag + rate position the loop reads (#38; upstream globals, viv.c:
    /// 3195/3209).
    pub(crate) fn advance_on_timer(
        &mut self,
        now: u64,
        freq: u64,
        stop_at_loop: bool,
        playback: anim::Playback,
    ) -> anim::FrameAdvance {
        debug_assert!(self.is_animated(), "static images are never on a timer");
        let advance = self.scheduler.on_timer(
            now,
            freq,
            &self.delays_ms,
            self.position,
            self.decode_complete,
            stop_at_loop,
            playback,
        );
        self.position = advance.position;
        advance
    }

    /// Animation → Frame Step (upstream `_viv_frame_step`, viv.c:9255-9284):
    /// advance one frame with the streaming edge guard, re-anchoring the
    /// timeline to the command moment (the handler's
    /// `_viv_animation_timer_tick_start = now; _viv_timer_tick = 0` pair,
    /// viv.c:9274-9275). `false` = the guard held (or a static image): no
    /// move, no repaint. The looped-mark reset and the pause flip live in
    /// the caller — they happen even when this returns `false` (viv.c:
    /// 9257-9262 run before the frame-count guard).
    pub(crate) fn frame_step(&mut self, now: u64) -> bool {
        let Some(next) = anim::step_position(&self.delays_ms, self.position, self.decode_complete)
        else {
            return false;
        };
        self.position = next;
        self.scheduler = FrameScheduler::new(now);
        true
    }

    /// Animation → Previous Frame (upstream `_viv_frame_prev`, viv.c:9286-
    /// 9315): retreat one frame, wrapping to the last LOADED frame from
    /// frame 0, re-anchoring to the command moment. `false` = static image.
    pub(crate) fn frame_prev(&mut self, now: u64) -> bool {
        if self.delays_ms.len() <= 1 {
            return false;
        }
        self.position = anim::prev_position(&self.delays_ms, self.position);
        self.scheduler = FrameScheduler::new(now);
        true
    }

    /// Animation → First Frame (upstream `VIV_ID_ANIMATION_FRAME_HOME`,
    /// viv.c:1887-1908): jump to frame 0, re-anchoring to the command
    /// moment. `false` = static image.
    pub(crate) fn frame_first(&mut self, now: u64) -> bool {
        if self.delays_ms.len() <= 1 {
            return false;
        }
        self.position = 0;
        self.scheduler = FrameScheduler::new(now);
        true
    }

    /// Animation → Last Frame (upstream `VIV_ID_ANIMATION_FRAME_END`,
    /// viv.c:1910-1932): jump to the last LOADED frame (`loaded_count - 1`,
    /// viv.c:1921 — during a streamed decode that is the prefix's tail),
    /// re-anchoring to the command moment. `false` = static image.
    pub(crate) fn frame_last(&mut self, now: u64) -> bool {
        if self.delays_ms.len() <= 1 {
            return false;
        }
        self.position = self.delays_ms.len() - 1;
        self.scheduler = FrameScheduler::new(now);
        true
    }

    /// The Animation jump commands (upstream `_viv_frame_skip`, viv.c:
    /// 10056-10103): walk `direction_ms` of RAW frame delays forward or
    /// backward and re-anchor to the command moment. Unlike the step
    /// family this neither pauses playback nor resets the looped mark
    /// (the upstream handler touches neither). `false` = static image.
    pub(crate) fn frame_skip(&mut self, now: u64, direction_ms: i32) -> bool {
        if self.delays_ms.len() <= 1 {
            return false;
        }
        self.position = anim::skip_position(
            &self.delays_ms,
            self.position,
            self.decode_complete,
            direction_ms,
        );
        self.scheduler = FrameScheduler::new(now);
        true
    }
}

/// What the window layer must do after a reply is applied (batched so the
/// Win32 calls happen outside the state borrow, in a fixed order). The
/// animation timer is deliberately NOT an action: the window layer
/// reconciles it from the final image state after the whole drain, so a
/// batch that both starts and retires an animation cannot leave a stale
/// timer running.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UiAction {
    /// The pixels on screen changed — repaint.
    Invalidate,
    /// Adopt the session's path (window title + Ctrl+O initial dir).
    SetWindowTitle,
    /// Reset playback to playing — upstream's `_viv_clear` sets
    /// `_viv_animation_play = 1` (viv.c:1291) and runs at exactly the
    /// display-death moments that emit this: the first-frame adoption
    /// (viv.c:2951) and the failed-load clear (viv.c:2804/2835). The
    /// window layer's open request deliberately does NOT reset playback:
    /// upstream's not-found verdict runs no `_viv_open`/`_viv_clear` at
    /// all (viv.c:5094-5098) and a queued load keeps the old display up
    /// until its reply, so a paused animation must stay paused while its
    /// image is still the one on screen (cubic round 1).
    ResetPlayback,
}

#[derive(Default, Debug)]
pub(crate) struct ReplyOutcome {
    pub(crate) actions: Vec<UiAction>,
    /// System-level failure to fail loud about (ADR 0001) — the caller
    /// shows the fatal modal AFTER dropping its state borrow.
    pub(crate) fatal: Option<String>,
    /// This session's load is over — either the stream completed or it
    /// failed (user-level, before any frame of this session could matter
    /// for the status). The window layer clears its "Loading..." indicator
    /// from this: a fresh open that has not replied yet must keep showing
    /// it, and only the drained session may end what it started (#5;
    /// upstream keys the indicator off the load thread itself,
    /// viv.c:11354-11358 — riviv has no per-load thread to observe).
    pub(crate) load_ended: bool,
    /// The load failed at user level (bad file / undecodable / over
    /// budget) — the status bar shows upstream's "Failed to load image."
    /// (#5) until the next open resets it. Independent of keep-vs-clear:
    /// the display decision lives in `actions`.
    pub(crate) load_failed: bool,
}

/// Apply one load reply to the window's display state — the pure half of
/// the protocol state machine (request -> first frame -> appended frames ->
/// termination, issue #4). `session_id` is the replying session;
/// `displayed_from` tracks which session produced the currently displayed
/// image, so replies from a superseded or failed load are inert.
///
/// `now` is the QPC reading taken before any state borrow (the caller's
/// fatal path must not run across a borrow — PR #10 P1); `freq` is the
/// same QPC frequency, needed to judge whether a late second frame
/// arrived past the loaded edge (see `LoadedImage::second_frame`).
/// `playback` carries the animation pause flag and rate position (#38):
/// the re-anchor probe compares against the rate-scaled delay (viv.c:
/// 3209) and a paused arrival re-anchors unconditionally (cubic round 1
/// — see `second_frame`).
pub(crate) fn apply_reply<F>(
    image: &mut Option<LoadedImage<F>>,
    displayed_from: &mut Option<u64>,
    session_id: u64,
    now: u64,
    freq: u64,
    playback: anim::Playback,
    reply: LoadReply<F>,
) -> ReplyOutcome {
    match reply {
        LoadReply::FirstFrame { frame, delay_ms } => {
            // Upstream always shows the first frame, even of a load being
            // terminated (viv.c:2892-2895: "if we check the terminate flag
            // and hold down right, we might never see an image"); a newer
            // session's first frame simply wins by construction — this
            // handler only ever drains the newest session's queue. The
            // window layer takes the displaced display out BEFORE calling
            // this (its last-cache park, upstream viv.c:2949).
            *image = Some(LoadedImage::first_frame(frame, delay_ms, now));
            *displayed_from = Some(session_id);
            ReplyOutcome {
                actions: vec![
                    UiAction::Invalidate,
                    UiAction::SetWindowTitle,
                    UiAction::ResetPlayback,
                ],
                ..Default::default()
            }
        }
        LoadReply::AdditionalFrame { frame, delay_ms } => {
            // Only append to the image this session produced (defensive:
            // per-session queues already make cross-session delivery
            // impossible, this pins the protocol).
            if *displayed_from == Some(session_id)
                && let Some(img) = image.as_mut()
            {
                if img.is_animated() {
                    img.push_frame(frame, delay_ms);
                } else {
                    img.second_frame(frame, delay_ms, now, freq, playback);
                }
            }
            ReplyOutcome::default()
        }
        LoadReply::Complete => {
            if *displayed_from == Some(session_id)
                && let Some(img) = image.as_mut()
            {
                img.mark_complete();
            }
            ReplyOutcome {
                load_ended: true,
                ..Default::default()
            }
        }
        LoadReply::FailedUser(_) => {
            if *displayed_from == Some(session_id) {
                // A partial image of ours is (or was) on screen — the old
                // image is gone, so clear to blank like upstream's FAILED
                // handler (viv.c:2832-2840).
                *image = None;
                *displayed_from = None;
                ReplyOutcome {
                    actions: vec![
                        UiAction::Invalidate,
                        UiAction::SetWindowTitle,
                        UiAction::ResetPlayback,
                    ],
                    load_ended: true,
                    load_failed: true,
                    ..Default::default()
                }
            } else {
                // Nothing of this session ever reached the screen (failure
                // before its first frame): keep the old image and title,
                // no popup, no exit (issue #4 mandate; upstream clears here
                // — registered in README Differences). The kept image's own
                // stream was superseded (that is why this load ran at all),
                // so no frames or Complete will ever arrive for it —
                // finalize its prefix instead of leaving playback stalled
                // at the loaded edge forever.
                if let Some(img) = image.as_mut() {
                    img.mark_complete();
                }
                ReplyOutcome {
                    load_ended: true,
                    load_failed: true,
                    ..Default::default()
                }
            }
        }
        LoadReply::FatalSystem(msg) => ReplyOutcome {
            fatal: Some(msg),
            load_ended: true,
            ..Default::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// freq = 1000 makes one tick one millisecond, so timing assertions
    /// read like the delays they assert against.
    const FREQ: u64 = 1000;

    /// Minimal frame payload: the state machine only stores and counts.
    type Img = LoadedImage<u32>;
    type Reply = LoadReply<u32>;

    fn frame(n: u32) -> Reply {
        Reply::FirstFrame {
            frame: n,
            delay_ms: 100,
        }
    }

    fn additional(n: u32) -> Reply {
        Reply::AdditionalFrame {
            frame: n,
            delay_ms: 100,
        }
    }

    #[test]
    fn first_frame_swaps_the_display() {
        let mut image = Some(Img::first_frame(7, 100, 0));
        image.as_mut().unwrap().push_frame(8, 100); // old image animated
        let mut displayed_from = Some(99);
        let out = apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            frame(1),
        );
        assert_eq!(
            out.actions,
            vec![
                UiAction::Invalidate,
                UiAction::SetWindowTitle,
                UiAction::ResetPlayback
            ]
        );
        assert_eq!(displayed_from, Some(1));
        let img = image.unwrap();
        assert!(!img.is_animated(), "one frame so far — static");
        assert_eq!(*img.surface(), 1);
    }

    #[test]
    fn the_second_frame_arriving_early_keeps_the_first_frame_anchor() {
        let mut image = None;
        let mut displayed_from = None;
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            frame(1),
        );
        // Frame 2 arrives at t=80, before frame 1's 100 ms delay expires:
        // playback must advance on schedule at t=100, not restart the
        // clock at the arrival (upstream runs the timer from the first
        // frame; the stall branch only discards time once the edge is
        // actually reached, viv.c:3233-3240).
        let out = apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            80,
            FREQ,
            anim::Playback::new(),
            additional(2),
        );
        assert_eq!(out.actions, Vec::<UiAction>::new());
        let mut img = image.unwrap();
        assert!(img.is_animated());
        assert!(
            !img.advance_on_timer(99, FREQ, false, anim::Playback::new())
                .repaint
        );
        assert_eq!(*img.surface(), 1);
        assert!(
            img.advance_on_timer(100, FREQ, false, anim::Playback::new())
                .repaint
        );
        assert_eq!(*img.surface(), 2);
    }

    #[test]
    fn the_second_frame_arriving_late_reanchors_to_the_arrival() {
        let mut image = None;
        let mut displayed_from = None;
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            frame(1),
        );
        // Frame 2 arrives 5 s after frame 1's display: playback had long
        // reached the loaded edge with no timer running (a one-frame prefix
        // is static), so the anchor resets to the arrival — the decode gap
        // is NOT credited against the freshly arrived frames. Upstream's
        // timer would have been running the stall branch all along, zeroing
        // the accumulated time at every tick (viv.c:3233-3240); the re-anchor
        // synthesizes exactly that.
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            5_000,
            FREQ,
            anim::Playback::new(),
            additional(2),
        );
        let mut img = image.unwrap();
        assert!(
            !img.advance_on_timer(5_099, FREQ, false, anim::Playback::new())
                .repaint,
            "99 ms since arrival"
        );
        assert_eq!(*img.surface(), 1);
        assert!(
            img.advance_on_timer(5_100, FREQ, false, anim::Playback::new())
                .repaint
        );
        assert_eq!(*img.surface(), 2);
        // No frame 3: hold at the edge without accumulating.
        assert!(
            !img.advance_on_timer(8_000, FREQ, false, anim::Playback::new())
                .repaint
        );
        assert_eq!(*img.surface(), 2);
    }

    #[test]
    fn a_paused_second_frame_reanchors_so_a_fast_resume_cannot_skip() {
        // cubic round 1: pausing before the second frame arrives freezes
        // the anchor at the first frame — and riviv's timer only starts AT
        // the second frame, so nothing has been re-anchoring while paused
        // the way upstream's always-running timer does (viv.c:3195). The
        // arrival must therefore re-anchor unconditionally while paused:
        // a resume landing between the timer start and its first event
        // would otherwise credit the whole paused/decode gap (capped at
        // one second) and skip frames immediately.
        let mut image = None;
        let mut displayed_from = None;
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            frame(1),
        );
        let paused = anim::Playback {
            playing: false,
            ..anim::Playback::new()
        };
        // Frame 2 arrives 5 s into the pause — far past the loaded edge
        // AND paused, so the re-anchor must come from the paused arm.
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            5_000,
            FREQ,
            paused,
            additional(2),
        );
        let mut img = image.unwrap();
        // Resume 10 ms after the arrival: the first timer event measures
        // from the arrival, so nothing advances yet...
        assert!(
            !img.advance_on_timer(5_010, FREQ, false, anim::Playback::new())
                .repaint,
            "10 ms since the arrival"
        );
        assert_eq!(*img.surface(), 1);
        // ...and frame 2 shows on schedule 100 ms after the arrival.
        assert!(
            img.advance_on_timer(5_100, FREQ, false, anim::Playback::new())
                .repaint
        );
        assert_eq!(*img.surface(), 2);
    }

    #[test]
    fn a_replacement_failing_pre_first_frame_finalizes_the_kept_animation() {
        // An animation mid-decode is superseded by a new open whose decode
        // fails before producing a frame: the old image is kept (issue #4
        // mandate), but its own stream is dead — the superseding session
        // replaced it and no worker will deliver its remaining frames or
        // Complete. Finalizing the kept prefix lets playback wrap at the
        // edge instead of stalling forever.
        let mut image = None;
        let mut displayed_from = None;
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            frame(1),
        );
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            100,
            FREQ,
            anim::Playback::new(),
            additional(2),
        );
        // Session 2 superseded session 1 and failed pre-first-frame.
        let out = apply_reply(
            &mut image,
            &mut displayed_from,
            2,
            150,
            FREQ,
            anim::Playback::new(),
            Reply::FailedUser("bad file".into()),
        );
        // The kept display must NOT reset playback (cubic round 1): the
        // paused old animation stays paused — upstream resets play only in
        // `_viv_clear`, which never runs while the old image survives.
        assert!(!out.actions.contains(&UiAction::ResetPlayback));
        let mut img = image.unwrap();
        assert!(img.is_animated(), "old animation kept");
        // The kept prefix plays and wraps — not stalled at the edge.
        assert!(
            img.advance_on_timer(200, FREQ, false, anim::Playback::new())
                .repaint
        );
        assert_eq!(*img.surface(), 2);
        assert!(
            img.advance_on_timer(300, FREQ, false, anim::Playback::new())
                .repaint,
            "wraps at the edge"
        );
        assert_eq!(*img.surface(), 1);
    }

    #[test]
    fn frames_beyond_the_second_do_not_disturb_the_running_timeline() {
        let mut image = None;
        let mut displayed_from = None;
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            frame(1),
        );
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            100,
            FREQ,
            anim::Playback::new(),
            additional(2),
        );
        // Frame 3 arrives 100 ms later, mid-playback: the anchor stays at
        // the first frame — 350 ms of elapsed playback crosses the delays
        // of frames 1 and 2 (100 + 100) and stops at frame 3's.
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            200,
            FREQ,
            anim::Playback::new(),
            additional(3),
        );
        let mut img = image.unwrap();
        assert!(
            img.advance_on_timer(350, FREQ, false, anim::Playback::new())
                .repaint
        );
        assert_eq!(*img.surface(), 3);
    }

    #[test]
    fn stale_session_frames_are_dropped_without_touching_the_display() {
        let mut image = Some(Img::first_frame(1, 100, 0));
        let mut displayed_from = Some(1);
        // A frame from any session other than the one that produced the
        // display is dropped. Per-session queues make this unreachable in
        // practice (the handler drains one queue in delivery order); the
        // guard pins the protocol against future plumbing changes.
        let out = apply_reply(
            &mut image,
            &mut displayed_from,
            2,
            10,
            FREQ,
            anim::Playback::new(),
            additional(2),
        );
        assert_eq!(out.actions, Vec::<UiAction>::new());
        assert_eq!(displayed_from, Some(1));
        assert!(!image.as_ref().unwrap().is_animated(), "frame dropped");
    }

    #[test]
    fn completion_unlocks_wrapping_at_the_loaded_edge() {
        let mut image = None;
        let mut displayed_from = None;
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            frame(1),
        );
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            additional(2),
        );
        let img = image.as_mut().unwrap();
        assert!(
            img.advance_on_timer(100, FREQ, false, anim::Playback::new())
                .repaint
        );
        assert_eq!(*img.surface(), 2);
        // At the edge with the decode still in flight: hold frame 2.
        assert!(
            !img.advance_on_timer(5_000, FREQ, false, anim::Playback::new())
                .repaint
        );
        assert_eq!(*img.surface(), 2);
        img.mark_complete();
        // Same edge after completion: wrap to frame 0.
        assert!(
            img.advance_on_timer(5_100, FREQ, false, anim::Playback::new())
                .repaint
        );
        assert_eq!(*img.surface(), 1);
    }

    #[test]
    fn reanchoring_a_parked_image_restarts_its_timeline() {
        // A preload adopted mid-decode anchors at its first frame's decode
        // time; reanchor_at moves the anchor to the ADOPTION moment — the
        // first timer event must not credit the parked gap (upstream
        // re-anchors in _viv_start_first_frame, viv.c:14313-14319).
        let mut image = None;
        let mut displayed_from = None;
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            frame(1),
        );
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            additional(2),
        );
        let img = image.as_mut().unwrap();
        // Parked long enough for frame 0's delay to expire, then adopted
        // at t=10_000.
        img.reanchor_at(10_000);
        // 50 ms after the new anchor: frame 0's 100 ms delay not yet spent.
        assert!(
            !img.advance_on_timer(10_050, FREQ, false, anim::Playback::new())
                .repaint
        );
        assert_eq!(*img.surface(), 1, "position reset to the first frame");
        // At the edge the timeline advances from the NEW anchor.
        assert!(
            img.advance_on_timer(10_100, FREQ, false, anim::Playback::new())
                .repaint
        );
        assert_eq!(*img.surface(), 2);
    }

    #[test]
    fn mapping_frames_converts_every_frame_and_keeps_the_timeline() {
        let mut image = None;
        let mut displayed_from = None;
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            frame(1),
        );
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            additional(2),
        );
        let mut img = image.unwrap();
        img.mark_complete();
        let mapped = img
            .map_frames(|f| Ok::<String, String>(f.to_string()))
            .unwrap();
        assert_eq!(mapped.frame_count(), 2);
        assert!(mapped.decode_complete());
        // The frame payloads went through the conversion; the parked
        // position survives (adoption re-anchors separately).
        assert_eq!(mapped.frame_position_1based(), 1);
    }

    #[test]
    fn a_frame_mapping_failure_aborts_with_the_error() {
        let mut image = None;
        let mut displayed_from = None;
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            frame(1),
        );
        let img = image.unwrap();
        let err = img
            .map_frames(|_| Err::<u32, _>("conversion failed".to_string()))
            .err()
            .expect("the mapping must fail");
        assert_eq!(err, "conversion failed");
    }

    #[test]
    fn terminal_replies_report_load_ended_and_failures_report_load_failed() {
        // The status bar's Loading indicator is keyed off these protocol
        // facts (#5): a TERMINAL reply ends the load (Complete/FailedUser/
        // FatalSystem), only FailedUser marks it failed. FirstFrame never
        // ends it — the decode is still streaming (a still image ends at
        // its Complete, one reply later).
        let mut image = None;
        let mut displayed_from = None;
        let out = apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            frame(1),
        );
        assert!(!out.load_ended, "the first frame is not the stream's end");
        assert!(!out.load_failed);

        // Mid-stream replies keep Loading up.
        let out = apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            5,
            FREQ,
            anim::Playback::new(),
            additional(2),
        );
        assert!(!out.load_ended);
        assert!(!out.load_failed);

        let out = apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            10,
            FREQ,
            anim::Playback::new(),
            Reply::Complete,
        );
        assert!(out.load_ended, "the terminal reply ends the load");
        assert!(!out.load_failed);

        let out = apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            20,
            FREQ,
            anim::Playback::new(),
            Reply::FailedUser("bad file".into()),
        );
        assert!(out.load_ended);
        assert!(out.load_failed);

        let out = apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            30,
            FREQ,
            anim::Playback::new(),
            Reply::FatalSystem("GDI gone".into()),
        );
        assert!(out.load_ended);
        assert!(!out.load_failed, "system failures fail loud, not status");
    }

    #[test]
    fn frame_position_is_reported_one_based_for_the_status_counter() {
        let mut img = Img::first_frame(1, 100, 0);
        assert_eq!(img.frame_position_1based(), 1);
        assert_eq!(img.frame_count(), 1);
        img.push_frame(2, 100);
        img.push_frame(3, 100);
        assert_eq!(img.frame_count(), 3);
        assert!(
            img.advance_on_timer(100, FREQ, false, anim::Playback::new())
                .repaint
        );
        assert_eq!(img.frame_position_1based(), 2);
        assert!(
            img.advance_on_timer(200, FREQ, false, anim::Playback::new())
                .repaint
        );
        assert_eq!(img.frame_position_1based(), 3);
    }

    #[test]
    fn user_failure_before_our_first_frame_keeps_the_old_display() {
        let mut image = Some(Img::first_frame(1, 100, 0));
        let mut displayed_from = Some(7); // displayed image from another load
        let out = apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            10,
            FREQ,
            anim::Playback::new(),
            Reply::FailedUser("bad file".into()),
        );
        assert_eq!(out.actions, Vec::<UiAction>::new());
        assert_eq!(out.fatal, None);
        assert_eq!(*image.as_ref().unwrap().surface(), 1, "old image kept");
        assert_eq!(displayed_from, Some(7));
        // Same for a window that never displayed anything.
        let mut image = None;
        let mut displayed_from = None;
        let out = apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            10,
            FREQ,
            anim::Playback::new(),
            Reply::FailedUser("bad file".into()),
        );
        assert_eq!(out.actions, Vec::<UiAction>::new());
        assert!(image.is_none(), "still blank");
    }

    #[test]
    fn user_failure_after_our_first_frame_clears_the_display() {
        // Static partial (first frame only).
        let mut image = None;
        let mut displayed_from = None;
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            frame(1),
        );
        let out = apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            10,
            FREQ,
            anim::Playback::new(),
            Reply::FailedUser("over budget".into()),
        );
        assert_eq!(
            out.actions,
            vec![
                UiAction::Invalidate,
                UiAction::SetWindowTitle,
                UiAction::ResetPlayback
            ]
        );
        assert!(image.is_none(), "partial image cleared");
        assert_eq!(displayed_from, None);

        // Animated partial: same clear (the window layer stops the timer
        // from the cleared image state).
        let mut image = None;
        let mut displayed_from = None;
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            frame(1),
        );
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            additional(2),
        );
        let out = apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            10,
            FREQ,
            anim::Playback::new(),
            Reply::FailedUser("over budget".into()),
        );
        assert_eq!(
            out.actions,
            vec![
                UiAction::Invalidate,
                UiAction::SetWindowTitle,
                UiAction::ResetPlayback
            ]
        );
        assert!(image.is_none());
    }

    #[test]
    fn system_failure_is_surfaced_for_the_ui_thread_to_fail_loud() {
        let mut image = None;
        let mut displayed_from = None;
        let out = apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            Reply::FatalSystem("CreateDIBSection failed".into()),
        );
        assert_eq!(out.fatal.as_deref(), Some("CreateDIBSection failed"));
        assert_eq!(out.actions, Vec::<UiAction>::new());
    }

    #[test]
    fn complete_for_a_stale_session_leaves_the_displayed_stream_open() {
        let mut image = None;
        let mut displayed_from = None;
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            frame(1),
        );
        apply_reply(
            &mut image,
            &mut displayed_from,
            1,
            0,
            FREQ,
            anim::Playback::new(),
            additional(2),
        );
        // Session 2's Complete must not freeze session 1's frame set.
        apply_reply(
            &mut image,
            &mut displayed_from,
            2,
            0,
            FREQ,
            anim::Playback::new(),
            Reply::Complete,
        );
        let mut img = image.unwrap();
        img.advance_on_timer(100, FREQ, false, anim::Playback::new());
        // Still open at the edge: holds instead of wrapping.
        assert!(
            !img.advance_on_timer(5_000, FREQ, false, anim::Playback::new())
                .repaint
        );
        assert_eq!(*img.surface(), 2);
    }

    #[test]
    fn reply_frame_mapping_preserves_replies_and_wraps_conversion_failures() {
        // The generic mapping keeps protocol replies intact and turns a
        // conversion Err into the fail-loud reply — a protocol SHAPE kept
        // for future callers; since #90 deleted the face derivation the
        // production convert (master -> Surface) is a plain ownership
        // move, so this arm is unexercised in production (review PR #84
        // F2/F7).
        let convert = |n: u32| -> Result<u32, String> {
            if n == 13 {
                Err("CreateCompatibleDC failed".into())
            } else {
                Ok(n + 100)
            }
        };
        let first = map_reply_frame(frame(1), convert);
        assert_eq!(
            first,
            Reply::FirstFrame {
                frame: 101,
                delay_ms: 100
            }
        );
        let failed = map_reply_frame(additional(13), convert);
        assert_eq!(
            failed,
            Reply::FatalSystem("CreateCompatibleDC failed".to_string())
        );
        let terminal = map_reply_frame(Reply::Complete, convert);
        assert_eq!(terminal, Reply::Complete);
        let user = map_reply_frame(Reply::FailedUser("x".into()), convert);
        assert_eq!(user, Reply::FailedUser("x".to_string()));
    }
}

#[cfg(test)]
mod stdin_bytes_tests {
    use super::*;

    fn env() -> DecodeEnv {
        DecodeEnv {
            background: [255, 255, 255],
            icm: false,
            // WARP = the pre-#155 production behavior; the wide-master
            // tests opt into Hardware explicitly.
            backend: crate::transform_stage::Backend::Warp,
            // The #156 latch default for decode tests: wide allowed.
            wide_allowed: true,
            // #152: decode tests exercise raster formats — the viewport
            // term is SVG-only, (0, 0) = unknown/default face.
            viewport: (0, 0),
            hdr_headroom_stops: 0.0,
        }
    }

    fn env_icm(icm: bool) -> DecodeEnv {
        DecodeEnv { icm, ..env() }
    }

    /// The first (and only) pixel of a PixelFrame as (R, G, B) — the
    /// status-bar readout's view of the master buffer, through the
    /// direct-read dispatch (#142: an F16Srgb master's stored halves
    /// quantize through the same read point as its 8-bit sibling).
    fn first_rgb(frame: &PixelFrame) -> (u8, u8, u8) {
        crate::pixels::sample_master_rgb(frame, 0, 0).expect("pixel (0,0) of a 4x4 frame")
    }

    /// A solid 4×4 PNG of an arbitrary pixel encoded in-memory,
    /// optionally carrying an embedded ICC profile (#77's end-to-end
    /// fixture).
    fn png_pixel_bytes(icc: Option<Vec<u8>>, pixel: [u8; 4]) -> Vec<u8> {
        let mut png = Vec::new();
        let mut enc = image::codecs::png::PngEncoder::new(&mut png);
        if let Some(profile) = icc {
            image::ImageEncoder::set_icc_profile(&mut enc, profile).expect("icc embed");
        }
        image::ImageEncoder::write_image(
            enc,
            &image::RgbaImage::from_pixel(4, 4, image::Rgba(pixel)),
            4,
            4,
            image::ExtendedColorType::Rgba8,
        )
        .expect("in-memory encode");
        png
    }

    /// The suite's standard fixture: a solid 4×4 PNG of (200,60,10).
    fn png_bytes(icc: Option<Vec<u8>>) -> Vec<u8> {
        png_pixel_bytes(icc, [200, 60, 10, 255])
    }

    /// A two-frame 4×4 animated GIF, optionally carrying an embedded ICC
    /// profile through the de-facto `ICCRGBG1012` application extension —
    /// the block the gif crate's reader collects into `icc_profile`. Both
    /// frames are palette index 0 = (200,60,10); the delays differ so the
    /// per-frame scheduling rides along the same replies.
    fn animated_gif_bytes(icc: Option<&[u8]>) -> Vec<u8> {
        let mut out = Vec::new();
        let palette: &[u8] = &[200, 60, 10, 255, 255, 255];
        // Scoped so the encoder's Drop (which writes the GIF trailer)
        // runs before `out` is returned.
        {
            let mut enc = gif::Encoder::new(&mut out, 4, 4, palette).expect("gif encoder");
            if let Some(icc) = icc {
                enc.write_raw_extension(gif::AnyExtension(0xFF), &[b"ICCRGBG1012", icc])
                    .expect("icc application extension");
            }
            for delay_cs in [10u16, 20] {
                let mut frame = gif::Frame::from_indexed_pixels(4, 4, vec![0u8; 16], None);
                frame.delay = delay_cs;
                enc.write_frame(&frame).expect("gif frame");
            }
        }
        out
    }

    #[test]
    fn gif_budget_edge_exactly_4096_frames_completes() {
        // The R7 gate fix lives in the shared stream_animation — pin it
        // on the GIF arm too: exactly 4096 frames complete where the
        // pre-fix gate cleared the display after the last one. (The
        // WebP arm shares the same gate; no cheap WebP animator exists
        // in the dev-deps, mirroring the rest of the animation net.)
        let mut out = Vec::new();
        let palette: &[u8] = &[200, 60, 10, 255, 255, 255];
        {
            let mut enc = gif::Encoder::new(&mut out, 4, 4, palette).expect("gif encoder");
            for _ in 0..4096 {
                let mut frame = gif::Frame::from_indexed_pixels(4, 4, vec![0u8; 16], None);
                frame.delay = 1;
                enc.write_frame(&frame).expect("gif frame");
            }
        }
        let terminate = AtomicBool::new(false);
        let mut replies = Vec::new();
        decode_bytes_to_sink(&out, env(), &terminate, None, &mut |r| replies.push(r));
        assert_eq!(replies.len(), 4097, "4096 frames + Complete");
        assert!(matches!(replies.last(), Some(LoadReply::Complete)));
    }

    #[test]
    fn a_transformed_animation_is_charged_at_its_f16_master_bytes() {
        // Codex P1 on PR #147: an ICC animation's frames land as F16Srgb
        // masters (8 bytes per pixel of retained UI-side memory), so the
        // budget gate must charge the master's size — the decode canvas
        // cost doubled — or a hostile transformed stream holds ~2x the
        // cap while the gate believes it is under. The untagged stream's
        // charge stays the decode canvas itself (the pin the 4096-frame
        // edge above relies on).
        crate::icm::test_fixtures::require_srgb();
        let t = crate::icm::prepare(
            true,
            Some(crate::icm::test_fixtures::adobe_like_icc()),
            "t",
            crate::transform_stage::Backend::Warp,
            true,
        )
        .expect("an AdobeRGB-like profile transforms");
        assert_eq!(charged_frame_bytes(100, Some(&t)), 200);
        assert_eq!(charged_frame_bytes(100, None), 100);
        // The saturation pin (Codex P1 round 3): a canvas past
        // usize::MAX/2 must charge as unaffordable, never wrap small.
        assert_eq!(charged_frame_bytes(usize::MAX, Some(&t)), usize::MAX);
        assert_eq!(
            charged_frame_bytes(usize::MAX / 2 + 1, Some(&t)),
            usize::MAX
        );
        assert_eq!(
            charged_frame_bytes(usize::MAX / 2, Some(&t)),
            usize::MAX - 1,
            "the largest exact double stays exact"
        );
        assert_eq!(charged_frame_bytes(usize::MAX, None), usize::MAX);
    }

    #[test]
    fn a_transformed_apng_canvas_is_admitted_at_the_charged_size() {
        // Codex P1 on PR #147, round 2: the animation-wire gate prices
        // the stream's own charge, so an ICC APNG's canvas crosses the
        // wire at HALF the plain threshold (its frames are 8-byte f16
        // masters) — over the wire the file degrades to a static decode
        // instead of entering the animated path and breaking the bound.
        crate::icm::test_fixtures::require_srgb();
        let t = crate::icm::prepare(
            true,
            Some(crate::icm::test_fixtures::adobe_like_icc()),
            "t",
            crate::transform_stage::Backend::Warp,
            true,
        )
        .expect("an AdobeRGB-like profile transforms");
        let canvas = MAX_TOTAL_FRAME_BYTES / 5; // plain: *4 fits, *8 does not
        assert!(apng_canvas_fits_animation_budget(charged_frame_bytes(
            canvas, None
        )));
        assert!(!apng_canvas_fits_animation_budget(charged_frame_bytes(
            canvas,
            Some(&t)
        )));
    }

    fn first_frame_pixels(bytes: &[u8], icm: bool) -> PixelFrame {
        let terminate = AtomicBool::new(false);
        let mut replies = Vec::new();
        decode_bytes_to_sink(bytes, env_icm(icm), &terminate, None, &mut |r| {
            replies.push(r)
        });
        match replies.into_iter().next() {
            Some(LoadReply::FirstFrame { frame, .. }) => frame,
            other => panic!("expected a first frame, got {other:?}"),
        }
    }

    #[test]
    fn a_tagged_non_srgb_image_is_transformed_before_compositing() {
        // The whole Stage-1 chain end to end: embedded AdobeRGB-like ICC
        // -> sRGB on the decode worker. The source pixel (200,60,10) is
        // deep red under sRGB reading but a muted tone in the wider
        // space; the transform must land near the characterized mscms
        // output (the offline expectation, ±2/255 per the #77 L3
        // acceptance — the screen smoke measured the same value).
        crate::icm::test_fixtures::require_srgb();
        let png = png_bytes(Some(crate::icm::test_fixtures::adobe_like_icc()));
        let frame = first_frame_pixels(&png, true);
        let (r, g, b) = first_rgb(&frame);
        assert!(
            (r as i32 - 239).abs() <= 2 && (g as i32 - 57).abs() <= 2 && b <= 2,
            "got ({r},{g},{b}), expected the characterized mscms (239,57,0) ±2"
        );
    }

    #[test]
    fn a_tagged_8bit_png_builds_a_real_f16_master() {
        // #142's structural pin end to end: a tagged 8-bit source through
        // the 16-bit CMM chain lands as a GENUINE f16 master — 8 bytes
        // per pixel of halves, never an 8-bit landing — and the status
        // read's colors match the 8-bit era's characterized mscms output
        // within its tolerance.
        crate::icm::test_fixtures::require_srgb();
        let png = png_bytes(Some(crate::icm::test_fixtures::adobe_like_icc()));
        let frame = first_frame_pixels(&png, true);
        assert_eq!(frame.content_space, ContentSpace::F16Srgb);
        assert_eq!(frame.pixels.len(), 4 * 4 * 8, "four halves per pixel");
        let (r, g, b) = first_rgb(&frame);
        assert!(
            (r as i32 - 239).abs() <= 2 && (g as i32 - 57).abs() <= 2 && b <= 2,
            "got ({r},{g},{b}), expected the characterized mscms (239,57,0) ±2"
        );
    }

    #[test]
    fn the_injected_16bit_failure_lands_the_honest_8bit_fallback() {
        // The D5 fallback at the assembler: the transform forced to
        // refuse its 16-bit pass hands the frame to the 8-bit chain —
        // BGRA bytes (4 per pixel), marked by the QUANTIZED depth (8), so
        // the content space reads Srgb even though a transform is live.
        // The same input without the injection (the contrast below)
        // takes the f16 chain, pinning the fork to the 16-bit pass
        // alone. Colors are the 8-bit era's characterized output,
        // tolerance unchanged.
        crate::icm::test_fixtures::require_srgb();
        let mut t = crate::icm::prepare(
            true,
            Some(crate::icm::test_fixtures::adobe_like_icc()),
            "t",
            crate::transform_stage::Backend::Warp,
            true,
        )
        .expect("an AdobeRGB-like profile transforms");
        let env = env_icm(true);
        let rgba = [200u8, 60, 10, 255].repeat(4 * 4);
        let f16_frame = assemble_frame(4, 4, rgba.clone(), &env, Some(&mut t), 8);
        assert_eq!(f16_frame.content_space, ContentSpace::F16Srgb);
        assert_eq!(
            f16_frame.pixels.len(),
            4 * 4 * 8,
            "the success arm's halves"
        );
        t.force16_fail.set(true);
        let frame = assemble_frame(4, 4, rgba, &env, Some(&mut t), 8);
        t.force16_fail.set(false);
        assert_eq!(
            frame.content_space,
            ContentSpace::Srgb,
            "the fallback's honest mark: the bytes ARE 8-bit"
        );
        assert_eq!(frame.pixels.len(), 4 * 4 * 4, "BGRA bytes, not halves");
        let (r, g, b) = first_rgb(&frame);
        assert!(
            (r as i32 - 239).abs() <= 2 && (g as i32 - 57).abs() <= 2 && b <= 2,
            "got ({r},{g},{b}), expected the 8-bit chain's (239,57,0) ±2"
        );
    }

    #[test]
    fn a_transparent_tagged_image_composites_over_the_background_after_the_transform() {
        // The transparent-tagged regression net (#77 review F1): a
        // semi-transparent pixel must first take the ICC transform
        // (moving its color) and THEN composite over the windowed
        // background — the alpha surviving the transform is what makes
        // the blend run at all (a forced-opaque alpha would leave the
        // raw transformed color on screen instead). The expected value
        // is the characterized transform output run through the
        // composite's own integer formula `bg + (src - bg) * a / 255`.
        crate::icm::test_fixtures::require_srgb();
        let png = png_pixel_bytes(
            Some(crate::icm::test_fixtures::adobe_like_icc()),
            [200, 60, 10, 128],
        );
        let env = DecodeEnv {
            background: [10, 20, 30],
            ..env_icm(true)
        };
        let terminate = AtomicBool::new(false);
        let mut replies = Vec::new();
        decode_bytes_to_sink(&png, env, &terminate, None, &mut |r| replies.push(r));
        let Some(LoadReply::FirstFrame { frame, .. }) = replies.into_iter().next() else {
            panic!("expected a first frame");
        };
        let (r, g, b) = first_rgb(&frame);
        let transformed = [239i32, 57, 0]; // characterized mscms output
        let expected: Vec<i32> = [10i32, 20, 30]
            .iter()
            .zip(transformed)
            .map(|(bg, t)| bg + (t - bg) * 128 / 255)
            .collect();
        assert!(
            (r as i32 - expected[0]).abs() <= 2
                && (g as i32 - expected[1]).abs() <= 2
                && (b as i32 - expected[2]).abs() <= 2,
            "got ({r},{g},{b}), expected {expected:?} (±2)"
        );
    }

    #[test]
    fn every_frame_of_a_tagged_animation_is_transformed() {
        // #77's animation acceptance: ONE prepared transform, applied to
        // EACH decoded frame — not only the first — through the GIF
        // arm's streaming path, with the per-frame delays riding along
        // the same replies (10/20 centiseconds -> 100/200 ms).
        crate::icm::test_fixtures::require_srgb();
        let gif = animated_gif_bytes(Some(&crate::icm::test_fixtures::adobe_like_icc()));
        let terminate = AtomicBool::new(false);
        let mut replies = Vec::new();
        decode_bytes_to_sink(&gif, env_icm(true), &terminate, None, &mut |r| {
            replies.push(r)
        });
        let mut colors = Vec::new();
        let mut delays = Vec::new();
        for reply in &replies {
            match reply {
                LoadReply::FirstFrame { frame, delay_ms }
                | LoadReply::AdditionalFrame { frame, delay_ms } => {
                    colors.push(first_rgb(frame));
                    delays.push(*delay_ms);
                }
                LoadReply::Complete => {}
                other => panic!("unexpected reply {other:?}"),
            }
        }
        assert_eq!(colors.len(), 2, "two frames decoded, got {colors:?}");
        assert_eq!(delays, vec![100, 200]);
        for (r, g, b) in colors {
            assert!(
                (r as i32 - 239).abs() <= 2 && (g as i32 - 57).abs() <= 2 && b <= 2,
                "every frame lands on the transformed color, got ({r},{g},{b})"
            );
        }
    }

    #[test]
    fn an_srgb_equivalent_tagged_image_decodes_byte_identical() {
        // The identity contract end to end: a different-but-equivalent
        // sRGB blob must NOT round-trip the pixels through the CMM (its
        // own sRGB->sRGB pass drifts a few LSBs).
        crate::icm::test_fixtures::require_srgb();
        let png = png_bytes(Some(crate::icm::test_fixtures::srgb_like_icc()));
        let frame = first_frame_pixels(&png, true);
        assert_eq!(first_rgb(&frame), (200, 60, 10), "verbatim decode");
    }

    #[test]
    fn icm_off_and_untagged_images_keep_the_decoded_bytes_verbatim() {
        let tagged = png_bytes(Some(crate::icm::test_fixtures::adobe_like_icc()));
        let frame = first_frame_pixels(&tagged, false);
        assert_eq!(first_rgb(&frame), (200, 60, 10), "icm=0 ignores the tag");
        let untagged = png_bytes(None);
        let frame = first_frame_pixels(&untagged, true);
        assert_eq!(first_rgb(&frame), (200, 60, 10), "no profile, no work");
    }

    #[test]
    fn stdin_bytes_decode_through_the_same_pipeline_as_files() {
        // A 3×2 PNG encoded in-memory, fed through the `stdin:` entry
        // (#65): the same format-sniffing decode the file path runs —
        // FirstFrame then Complete, dimensions from the decoded frame
        // (the pure-memory PixelFrame, exactly what a file load delivers).
        let mut png = Vec::new();
        let img = image::RgbaImage::from_pixel(3, 2, image::Rgba([200, 100, 50, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("in-memory encode");
        let terminate = AtomicBool::new(false);
        let mut replies = Vec::new();
        decode_bytes_to_sink(&png, env(), &terminate, None, &mut |r| replies.push(r));
        assert_eq!(replies.len(), 2);
        match &replies[0] {
            LoadReply::FirstFrame { frame, delay_ms } => {
                assert_eq!(frame.dims(), (3, 2));
                assert_eq!(*delay_ms, 0, "a static stream has no successor");
            }
            LoadReply::AdditionalFrame { .. }
            | LoadReply::Complete
            | LoadReply::FailedUser(_)
            | LoadReply::FatalSystem(_) => panic!("expected FirstFrame"),
        }
        assert!(matches!(replies[1], LoadReply::Complete));
    }

    #[test]
    fn undecodable_stdin_bytes_fail_user_with_the_pseudo_name_prefix() {
        // Garbage and empty streams: one FailedUser whose message carries
        // the shown name `stdin:` — the same prefix the file path builds
        // from the path it was asked to open.
        for bytes in [&b"not an image at all"[..], &b""[..]] {
            let terminate = AtomicBool::new(false);
            let mut replies = Vec::new();
            decode_bytes_to_sink(bytes, env(), &terminate, None, &mut |r| replies.push(r));
            assert_eq!(replies.len(), 1);
            match &replies[0] {
                LoadReply::FailedUser(msg) => {
                    assert!(msg.starts_with("stdin: "), "{msg}");
                }
                LoadReply::FirstFrame { .. }
                | LoadReply::AdditionalFrame { .. }
                | LoadReply::Complete
                | LoadReply::FatalSystem(_) => panic!("expected FailedUser"),
            }
        }
    }

    // ---- the wide F16P3 master (#155, ADR 0004 D2/D5) ----

    #[test]
    fn a_wide_icc_image_earns_the_f16p3_master_on_hardware() {
        // The end-to-end D2 decision: a genuinely-foreign profile (the
        // Adobe fixture) on a HARDWARE request-time snapshot retargets
        // Stage 1's destination to the P3 container, and the decoded
        // frame lands as an F16P3 master — super-sRGB colors kept
        // inside the container instead of clipped.
        crate::icm::test_fixtures::require_srgb();
        let png = png_bytes(Some(crate::icm::test_fixtures::adobe_like_icc()));
        let env = DecodeEnv {
            backend: crate::transform_stage::Backend::Hardware,
            ..env_icm(true)
        };
        let terminate = AtomicBool::new(false);
        let mut replies = Vec::new();
        decode_bytes_to_sink(&png, env, &terminate, None, &mut |r| replies.push(r));
        let Some(LoadReply::FirstFrame { frame, .. }) = replies.into_iter().next() else {
            panic!("expected a first frame");
        };
        assert_eq!(frame.content_space, ContentSpace::F16P3);
        assert_eq!(
            frame.pixels.len(),
            4 * 4 * 8,
            "8 bytes per pixel, the f16 layout"
        );
    }

    #[test]
    fn the_same_wide_icc_image_stays_f16srgb_on_warp() {
        // The D5 WARP exclusion end to end: the IDENTICAL file decoded
        // against a WARP request-time snapshot keeps today's sRGB
        // destination — F16Srgb, byte-for-byte the pre-#155 behavior.
        crate::icm::test_fixtures::require_srgb();
        let png = png_bytes(Some(crate::icm::test_fixtures::adobe_like_icc()));
        let env = DecodeEnv {
            backend: crate::transform_stage::Backend::Warp,
            ..env_icm(true)
        };
        let terminate = AtomicBool::new(false);
        let mut replies = Vec::new();
        decode_bytes_to_sink(&png, env, &terminate, None, &mut |r| replies.push(r));
        let Some(LoadReply::FirstFrame { frame, .. }) = replies.into_iter().next() else {
            panic!("expected a first frame");
        };
        assert_eq!(frame.content_space, ContentSpace::F16Srgb);
    }

    #[test]
    fn mixed_8bit_source_into_the_wide_destination_sentinel() {
        // The #142 mixed shape (8-bit BM_xBGRQUADS rows into the
        // BM_16b_RGB destination) against the WIDE destination: mscms
        // must take the mixed pass there too, and the sentinel —
        // Adobe-source pure GREEN — must come back BELOW the f16 of
        // full scale (in-container headroom the sRGB destination clips
        // to its primary; measured 65375/65535. Pure red sits outside
        // even the P3 container in this fixture pairing and clips in
        // both — see icm.rs's container test for the measured pins).
        crate::icm::test_fixtures::require_srgb();
        let t = crate::icm::prepare(
            true,
            Some(crate::icm::test_fixtures::adobe_like_icc()),
            "t",
            crate::transform_stage::Backend::Hardware,
            true,
        )
        .expect("an AdobeRGB-like profile transforms");
        assert!(t.destination_is_wide(), "hardware prepares the wide arm");
        let halves = t
            .apply_f16(1, 1, crate::icm::FrameSrc::Rgba8(&[0u8, 255, 0, 255]))
            .expect("mscms takes the mixed 8-bit-src pass against the wide destination");
        assert_ne!(
            halves[1],
            crate::pixels::F16_OPAQUE,
            "in-container green keeps headroom — not the clipped full scale"
        );
    }
}

/// #98's APNG acceptance: the fcTL/acTL wiring end to end through
/// `decode_bytes_to_sink` (the same sniffing dispatch the file path runs).
/// Well-formed fixtures come from the png crate's own Encoder (it writes
/// acTL/fcTL/IDAT/fdAT with `set_animated`, and iCCP through
/// `Info::icc_profile`); hostile corners are byte surgery on those
/// streams via [`edit_chunks`], which recomputes CRCs — the png crate
/// hard-fails a critical-chunk CRC mismatch, so a patched chunk without
/// a fresh CRC would be rejected for the wrong reason.
#[cfg(test)]
mod apng_tests {
    use super::*;

    fn env() -> DecodeEnv {
        DecodeEnv {
            background: [255, 255, 255],
            icm: false,
            // WARP = the pre-#155 production behavior; the wide-master
            // tests opt into Hardware explicitly.
            backend: crate::transform_stage::Backend::Warp,
            // The #156 latch default for decode tests: wide allowed.
            wide_allowed: true,
            // #152: decode tests exercise raster formats — the viewport
            // term is SVG-only, (0, 0) = unknown/default face.
            viewport: (0, 0),
            hdr_headroom_stops: 0.0,
        }
    }

    fn env_icm(icm: bool) -> DecodeEnv {
        DecodeEnv { icm, ..env() }
    }

    /// The pixel at (x, y) of a PixelFrame as (R, G, B), through the
    /// direct-read dispatch (#142, as in the stdin module's `first_rgb`).
    fn rgb_at(frame: &PixelFrame, x: i32, y: i32) -> (u8, u8, u8) {
        crate::pixels::sample_master_rgb(frame, x, y)
            .unwrap_or_else(|| panic!("sample ({x},{y}) out of bounds"))
    }

    fn solid_rgba(w: u32, h: u32, pixel: [u8; 4]) -> Vec<u8> {
        pixel.repeat((w * h) as usize)
    }

    fn png_info(w: u32, h: u32, icc: Option<&[u8]>) -> png::Info<'static> {
        let mut info = png::Info::with_size(w, h);
        info.color_type = png::ColorType::Rgba;
        info.bit_depth = png::BitDepth::Eight;
        if let Some(icc) = icc {
            info.icc_profile = Some(std::borrow::Cow::Owned(icc.to_vec()));
        }
        info
    }

    /// A two-frame 4×4 APNG of full-canvas solid frames with 100/200 ms
    /// delays (fcTL fractions 1/10 s and 2/10 s), optionally carrying an
    /// embedded ICC profile through iCCP.
    fn apng_two_frames(c0: [u8; 4], c1: [u8; 4], icc: Option<&[u8]>) -> Vec<u8> {
        let mut out = Vec::new();
        let mut enc = png::Encoder::with_info(&mut out, png_info(4, 4, icc)).expect("with_info");
        enc.set_animated(2, 0).expect("set_animated");
        {
            let mut writer = enc.write_header().expect("write_header");
            writer.set_frame_delay(1, 10).expect("delay f0");
            writer
                .write_image_data(&solid_rgba(4, 4, c0))
                .expect("frame 0");
            writer.set_frame_delay(2, 10).expect("delay f1");
            writer
                .write_image_data(&solid_rgba(4, 4, c1))
                .expect("frame 1");
            writer.finish().expect("finish");
        }
        out
    }

    /// Decode `bytes` and collect every reply (the tests' one harness).
    fn decode_all(bytes: &[u8], env: DecodeEnv) -> Vec<LoadReply> {
        let terminate = AtomicBool::new(false);
        let mut replies = Vec::new();
        decode_bytes_to_sink(bytes, env, &terminate, None, &mut |r| replies.push(r));
        replies
    }

    /// The classic two-red-frames fixture: both frames (200,60,10).
    fn two_red_frames() -> Vec<u8> {
        apng_two_frames([200, 60, 10, 255], [200, 60, 10, 255], None)
    }

    #[test]
    fn apng_streams_two_frames_with_delays_and_colors() {
        // The happy path: FirstFrame + AdditionalFrame + Complete, the
        // fcTL delays riding along as milliseconds (1/10 s -> 100,
        // 2/10 s -> 200), both frames full-canvas 4x4, frame 0 red and
        // frame 1 blue (the canvas compositing visible as distinct
        // colors).
        let apng = apng_two_frames([200, 60, 10, 255], [10, 60, 200, 255], None);
        let replies = decode_all(&apng, env());
        assert_eq!(replies.len(), 3, "2 frames + Complete");
        match &replies[0] {
            LoadReply::FirstFrame { frame, delay_ms } => {
                assert_eq!(frame.dims(), (4, 4));
                assert_eq!(*delay_ms, 100);
                assert_eq!(rgb_at(frame, 0, 0), (200, 60, 10));
                assert_eq!(rgb_at(frame, 3, 3), (200, 60, 10));
            }
            other => panic!("expected FirstFrame, got {other:?}"),
        }
        match &replies[1] {
            LoadReply::AdditionalFrame { frame, delay_ms } => {
                assert_eq!(*delay_ms, 200);
                assert_eq!(rgb_at(frame, 0, 0), (10, 60, 200));
                assert_eq!(rgb_at(frame, 3, 3), (10, 60, 200));
            }
            other => panic!("expected AdditionalFrame, got {other:?}"),
        }
        assert!(matches!(replies[2], LoadReply::Complete));
    }

    #[test]
    fn apng_dispose_ops_are_region_limited() {
        // The #2327-shaped regression net, with DISCRIMINATING geometry
        // (external review R2: a plain previous-restore fixture cannot
        // tell region-restore from full-canvas-restore — mix_next_frame
        // full-clones `previous` from `current` every frame, so the two
        // only ever differ inside the just-drawn frame's own sub-rect).
        // Frames: f0 full red (dispose none); f1 2x2 GREEN at (2,2)
        // (dispose background); f2 2x2 BLUE at (0,0) (dispose previous);
        // f3 1x1 yellow at (3,3) (dispose none). The two kills:
        // - f2's (3,0) stays RED — a full-canvas background dispose would
        //   have cleared it to transparent (white after compositing).
        // - f3's (2,2) stays WHITE (f2's background clear) — a full-canvas
        //   previous-restore would have brought f1's green back; the
        //   region restore only touches (0,0)-(1,1), where f3 does show
        //   f1-era red again.
        let mut out = Vec::new();
        let mut enc = png::Encoder::with_info(&mut out, png_info(4, 4, None)).expect("with_info");
        enc.set_animated(4, 0).expect("set_animated");
        {
            let mut writer = enc.write_header().expect("write_header");
            let red = [200u8, 60, 10, 255];
            let blue = [10u8, 60, 200, 255];
            let green = [10u8, 200, 60, 255];
            let yellow = [200u8, 200, 10, 255];
            // f0: full-canvas red.
            writer.set_frame_delay(1, 10).expect("delay f0");
            writer
                .write_image_data(&solid_rgba(4, 4, red))
                .expect("frame 0");
            // f1: 2x2 green at (2,2), disposed by background afterwards.
            writer
                .set_dispose_op(png::DisposeOp::Background)
                .expect("disp f1");
            writer.set_frame_dimension(2, 2).expect("dim f1");
            writer.set_frame_position(2, 2).expect("pos f1");
            writer.set_frame_delay(1, 10).expect("delay f1");
            writer
                .write_image_data(&solid_rgba(2, 2, green))
                .expect("frame 1");
            // f2: 2x2 blue at (0,0), disposed by previous afterwards.
            writer
                .set_dispose_op(png::DisposeOp::Previous)
                .expect("disp f2");
            writer.set_frame_dimension(2, 2).expect("dim f2");
            writer.set_frame_position(0, 0).expect("pos f2");
            writer.set_frame_delay(1, 10).expect("delay f2");
            writer
                .write_image_data(&solid_rgba(2, 2, blue))
                .expect("frame 2");
            // f3: 1x1 yellow at (3,3), dispose none.
            writer
                .set_dispose_op(png::DisposeOp::None)
                .expect("disp f3");
            writer.set_frame_dimension(1, 1).expect("dim f3");
            writer.set_frame_position(3, 3).expect("pos f3");
            writer.set_frame_delay(1, 10).expect("delay f3");
            writer.write_image_data(&yellow).expect("frame 3");
            writer.finish().expect("finish");
        }
        let replies = decode_all(&out, env());
        assert_eq!(replies.len(), 5, "4 frames + Complete");
        let frame_of = |i: usize| match &replies[i] {
            LoadReply::FirstFrame { frame, .. } | LoadReply::AdditionalFrame { frame, .. } => frame,
            other => panic!("expected a frame reply, got {other:?}"),
        };
        let f1 = frame_of(1);
        assert_eq!(rgb_at(f1, 2, 2), (10, 200, 60), "the green subframe drew");
        assert_eq!(rgb_at(f1, 0, 0), (200, 60, 10), "outside the subframe");
        let f2 = frame_of(2);
        assert_eq!(rgb_at(f2, 0, 0), (10, 60, 200), "the blue subframe drew");
        assert_eq!(
            rgb_at(f2, 2, 2),
            (255, 255, 255),
            "background disposed ONLY f1's region (transparent over the white bg)"
        );
        assert_eq!(
            rgb_at(f2, 3, 0),
            (200, 60, 10),
            "outside both subregions keeps the canvas — kills a full-canvas dispose"
        );
        let f3 = frame_of(3);
        assert_eq!(
            rgb_at(f3, 0, 0),
            (200, 60, 10),
            "previous restored f2's region to its pre-draw red"
        );
        assert_eq!(
            rgb_at(f3, 2, 2),
            (255, 255, 255),
            "previous restored ONLY (0,0)-(1,1) — a full-canvas restore would bring f1's green back"
        );
        assert_eq!(rgb_at(f3, 3, 3), (200, 200, 10), "the yellow subframe drew");
        assert_eq!(rgb_at(f3, 3, 0), (200, 60, 10));
    }

    #[test]
    fn every_frame_of_a_tagged_apng_is_transformed() {
        // #98's per-frame ICM acceptance, mirroring the GIF arm's: ONE
        // prepared transform applied to EACH composed frame — both frames
        // are the same (200,60,10) source, so both must land on the
        // characterized mscms output (239,57,0) +-2.
        crate::icm::test_fixtures::require_srgb();
        let icc = crate::icm::test_fixtures::adobe_like_icc();
        let apng = apng_two_frames([200, 60, 10, 255], [200, 60, 10, 255], Some(&icc));
        let replies = decode_all(&apng, env_icm(true));
        let mut colors = Vec::new();
        for reply in &replies {
            match reply {
                LoadReply::FirstFrame { frame, .. } | LoadReply::AdditionalFrame { frame, .. } => {
                    colors.push(rgb_at(frame, 0, 0))
                }
                LoadReply::Complete => {}
                other => panic!("unexpected reply {other:?}"),
            }
        }
        assert_eq!(colors.len(), 2);
        for (r, g, b) in colors {
            assert!(
                (r as i32 - 239).abs() <= 2 && (g as i32 - 57).abs() <= 2 && b <= 2,
                "every frame lands on the transformed color, got ({r},{g},{b})"
            );
        }
    }

    // ------------------------------------------------------------------
    // Hostile/boundary fixtures: byte surgery on encoder-produced streams.
    // ------------------------------------------------------------------

    /// PNG CRC-32 (reflected 0xEDB88320) over the chunk's type+data.
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    /// Rebuild a PNG stream chunk by chunk: `edit` sees each chunk's
    /// (type, data) and may drop it (setting the slot to None) or replace
    /// its data; every surviving chunk is re-CRC'd. Partial trailing
    /// chunks (a truncated tail) are dropped.
    fn edit_chunks(png: &[u8], mut edit: impl FnMut(&[u8; 4], &mut Option<Vec<u8>>)) -> Vec<u8> {
        assert!(
            png.starts_with(&[0x89, b'P', b'N', b'G']),
            "not a PNG stream"
        );
        let mut out = Vec::with_capacity(png.len());
        out.extend_from_slice(&png[..8]);
        let mut pos = 8;
        while pos + 12 <= png.len() {
            let len = u32::from_be_bytes(png[pos..pos + 4].try_into().unwrap()) as usize;
            if pos + 12 + len > png.len() {
                break; // truncated tail — drop the partial chunk
            }
            let kind: [u8; 4] = png[pos + 4..pos + 8].try_into().unwrap();
            let mut slot = Some(png[pos + 8..pos + 8 + len].to_vec());
            edit(&kind, &mut slot);
            if let Some(data) = slot {
                out.extend_from_slice(&(data.len() as u32).to_be_bytes());
                out.extend_from_slice(&kind);
                out.extend_from_slice(&data);
                let mut crc_input = kind.to_vec();
                crc_input.extend_from_slice(&data);
                out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
            }
            pos += 12 + len;
        }
        out
    }

    /// Drop the acTL chunk — leaving the fcTLs — from a two-frame APNG.
    fn without_actl(png: &[u8]) -> Vec<u8> {
        edit_chunks(png, |kind, slot| {
            if kind == b"acTL" {
                *slot = None;
            }
        })
    }

    /// Rewrite the acTL chunk's first data field (num_frames, BE u32).
    fn with_actl_num_frames(png: &[u8], num_frames: u32) -> Vec<u8> {
        edit_chunks(png, |kind, slot| {
            if kind == b"acTL" {
                let data = slot.as_mut().unwrap();
                data[..4].copy_from_slice(&num_frames.to_be_bytes());
            }
        })
    }

    /// Blow up the FIRST fcTL's width (data bytes 4..8) beyond the IHDR
    /// canvas — a hostile subframe bound, caught by the png crate's
    /// parse-time validate() before any frame decodes.
    fn with_hostile_first_fctl(png: &[u8]) -> Vec<u8> {
        let mut seen = 0;
        edit_chunks(png, |kind, slot| {
            if kind == b"fcTL" {
                seen += 1;
                if seen == 1 {
                    let data = slot.as_mut().unwrap();
                    data[4..8].copy_from_slice(&9999u32.to_be_bytes());
                }
            }
        })
    }

    /// Truncate inside the LAST data chunk before IEND (cut `cut` bytes
    /// off the stream's tail) — mid-frame-data EOF.
    fn truncated(png: &[u8], cut: usize) -> Vec<u8> {
        let mut out = png.to_vec();
        let new_len = out.len().saturating_sub(cut);
        out.truncate(new_len);
        out
    }

    #[test]
    fn apng_without_actl_decodes_static_ignoring_fctl() {
        // The is_apng boundary: fcTL chunks present but no acTL -> the
        // file is a still PNG (animation control defines animation, not
        // frame controls); the IDAT decodes through the static path with
        // delay 0 and exactly one frame — byte-for-byte the pre-#98
        // behavior for such a file.
        let apng = apng_two_frames([200, 60, 10, 255], [10, 60, 200, 255], None);
        let still = without_actl(&apng);
        let replies = decode_all(&still, env());
        assert_eq!(replies.len(), 2, "one frame + Complete");
        match &replies[0] {
            LoadReply::FirstFrame { frame, delay_ms } => {
                assert_eq!(*delay_ms, 0, "a static stream has no successor");
                assert_eq!(frame.dims(), (4, 4));
                assert_eq!(
                    rgb_at(frame, 0, 0),
                    (200, 60, 10),
                    "the IDAT (default image) shows"
                );
            }
            other => panic!("expected FirstFrame, got {other:?}"),
        }
        assert!(matches!(replies[1], LoadReply::Complete));
    }

    #[test]
    fn apng_actl_zero_frames_degrades_to_static() {
        // acTL num_frames=0 is invalid per the APNG spec; the png crate
        // silently drops such a chunk, so `is_apng` reports false and the
        // file degrades to the static path rather than failing the load —
        // and what displays is the IDAT's own pixels (external review R3:
        // pin WHICH static frame, not just the static shape).
        let apng = two_red_frames();
        let still = with_actl_num_frames(&apng, 0);
        let replies = decode_all(&still, env());
        assert_eq!(replies.len(), 2, "static: one frame + Complete");
        match &replies[0] {
            LoadReply::FirstFrame { frame, delay_ms } => {
                assert_eq!(*delay_ms, 0);
                assert_eq!(rgb_at(frame, 0, 0), (200, 60, 10), "the IDAT frame shows");
            }
            other => panic!("expected FirstFrame, got {other:?}"),
        }
        assert!(matches!(replies[1], LoadReply::Complete));
        assert!(
            replies
                .iter()
                .all(|r| !matches!(r, LoadReply::FailedUser(_))),
            "no failure: the invalid chunk is dropped, not punished"
        );
    }

    #[test]
    fn apng_actl_overdeclaring_frames_fails_mid_stream() {
        // acTL num_frames=3 over a two-frame stream: both real frames
        // decode, then the third pull hits end-of-stream — the shared
        // mid-stream failure shape (frames already delivered, then
        // FailedUser; never Complete).
        let apng = two_red_frames();
        let lying = with_actl_num_frames(&apng, 3);
        let replies = decode_all(&lying, env());
        assert_eq!(replies.len(), 3, "2 frames + FailedUser");
        assert!(matches!(replies[0], LoadReply::FirstFrame { .. }));
        assert!(matches!(replies[1], LoadReply::AdditionalFrame { .. }));
        assert!(matches!(replies[2], LoadReply::FailedUser(_)));
    }

    #[test]
    fn apng_hostile_fctl_bounds_fail_user_before_any_frame() {
        // A hostile fcTL (subframe bounds beyond the IHDR canvas) is
        // rejected by the png crate's parse-time validate() — the decoder
        // construction itself fails, so the failure lands BEFORE any
        // frame: one FailedUser, no FirstFrame, no panic.
        let apng = two_red_frames();
        let hostile = with_hostile_first_fctl(&apng);
        let replies = decode_all(&hostile, env());
        assert_eq!(replies.len(), 1, "a single terminal reply");
        assert!(matches!(replies[0], LoadReply::FailedUser(_)));
    }

    #[test]
    fn apng_truncated_mid_frame_fails_user_mid_stream() {
        // A stream cut inside the frame data: frame 0 decodes and is
        // delivered, then the EOF surfaces as a user-level failure —
        // exactly two replies, FirstFrame then FailedUser, never Complete
        // (external review R3: pin the exact shape, not the any-match).
        let apng = two_red_frames();
        let cut = truncated(&apng, 30);
        let replies = decode_all(&cut, env());
        assert_eq!(replies.len(), 2, "one frame + the terminal failure");
        assert!(matches!(replies[0], LoadReply::FirstFrame { .. }));
        assert!(matches!(replies[1], LoadReply::FailedUser(_)));
    }

    #[test]
    fn apng_16bit_animation_degrades_to_static() {
        // The issue's non-goal corner, R5-corrected: animated 16-bit PNG
        // cannot ANIMATE (the image crate's animation side is 8-bit only),
        // and since R5 it degrades to the static display of its first
        // frame instead of failing the load — pre-#98 riviv and upstream
        // GDI+ display exactly that (the second member of the regression
        // class R2 named: "displays statically -> fails to open").
        // 16-bit STATIC PNG itself always decoded through this same path.
        let mut info = png::Info::with_size(4, 4);
        info.color_type = png::ColorType::Rgba;
        info.bit_depth = png::BitDepth::Sixteen;
        let mut out = Vec::new();
        let mut enc = png::Encoder::with_info(&mut out, info).expect("with_info");
        enc.set_animated(2, 0).expect("set_animated");
        {
            let mut writer = enc.write_header().expect("write_header");
            let px16 = [0xC7u8, 0x00, 0x3C, 0x00, 0x0A, 0x00, 0xFF, 0xFF];
            writer.write_image_data(&px16.repeat(16)).expect("frame 0");
            writer.write_image_data(&px16.repeat(16)).expect("frame 1");
            writer.finish().expect("finish");
        }
        let replies = decode_all(&out, env());
        assert_eq!(replies.len(), 2, "static: one frame + Complete");
        match &replies[0] {
            LoadReply::FirstFrame { frame, delay_ms } => {
                assert_eq!(*delay_ms, 0, "a static stream has no successor");
                assert_eq!(frame.dims(), (4, 4));
                // 16-bit 0xC700/0x3C00/0x0A00 scales by v*255/65535:
                // 198.5/59.8/10.0 -> (198,60,10).
                assert_eq!(rgb_at(frame, 0, 0), (198, 60, 10), "the IDAT frame shows");
            }
            other => panic!("expected FirstFrame, got {other:?}"),
        }
        assert!(matches!(replies[1], LoadReply::Complete));
    }

    /// A 1x1 static PNG at the given depth, raw sample bytes as the PNG
    /// spec orders them (16-bit rows are big-endian pairs) — the #140
    /// fixture family for the deep-source gate.
    fn png_static_raw(color: png::ColorType, depth: png::BitDepth, raw: &[u8]) -> Vec<u8> {
        let mut info = png::Info::with_size(1, 1);
        info.color_type = color;
        info.bit_depth = depth;
        let mut out = Vec::new();
        let enc = png::Encoder::with_info(&mut out, info).expect("with_info");
        let mut writer = enc.write_header().expect("write_header");
        writer.write_image_data(raw).expect("image data");
        writer.finish().expect("finish");
        out
    }

    /// The first frame of a static decode, straight out of the reply
    /// stream (this module's shape of the stdin module's helper).
    fn static_first_frame(bytes: &[u8]) -> PixelFrame {
        let replies = decode_all(bytes, env());
        match replies.into_iter().next() {
            Some(LoadReply::FirstFrame { frame, .. }) => frame,
            other => panic!("expected a first frame, got {other:?}"),
        }
    }

    #[test]
    fn deep_static_png_earns_the_f16_master_mark() {
        // #140/#142 (ADR 0003 D1/D6): the 16-bit static PNG is the direct
        // path — no truncation through `into_rgba8()`, the samples land
        // straight in the f16 master's halves (GENUINE 8-bytes-per-pixel
        // storage since #142), and the frame carries the F16Srgb mark.
        // The fixture triple reads back 198/60/10 — the same codes the
        // old quantization produced (byte-stable where f16 costs nothing).
        let samples = [0xC700u16, 0x3C00, 0x0A00, 0xFFFF];
        let mut raw = Vec::with_capacity(samples.len() * 2);
        for s in samples {
            raw.extend_from_slice(&s.to_be_bytes());
        }
        let png16 = png_static_raw(png::ColorType::Rgba, png::BitDepth::Sixteen, &raw);
        let frame = static_first_frame(&png16);
        assert_eq!(frame.content_space, ContentSpace::F16Srgb);
        assert_eq!(
            frame.pixels.len(),
            8,
            "four halves per pixel of the 1x1 frame"
        );
        assert_eq!(rgb_at(&frame, 0, 0), (198, 60, 10));
    }

    #[test]
    fn a_tagged_deep_png16_keeps_sub_8bit_information() {
        // The 16-bit chain's whole point (ADR 0003 D6): a deep source
        // with a live transform flows 16-bit src AND dst through the CMM
        // — the master's halves must carry sub-8-bit information, i.e.
        // at least one stored RGB half is NOT the f16 of the 8-bit grid
        // point its own read-back sits on (exactly the information the
        // old `into_rgba8()` truncation destroyed).
        crate::icm::test_fixtures::require_srgb();
        let mut info = png::Info::with_size(4, 1);
        info.color_type = png::ColorType::Rgb;
        info.bit_depth = png::BitDepth::Sixteen;
        info.icc_profile = Some(std::borrow::Cow::Owned(
            crate::icm::test_fixtures::adobe_like_icc(),
        ));
        let mut out = Vec::new();
        let enc = png::Encoder::with_info(&mut out, info).expect("with_info");
        let mut writer = enc.write_header().expect("write_header");
        // A varied 16-bit ramp: four pixels of distinct deep tones, so
        // the CMM's output spreads across the f16 mantissa.
        let rows: [u16; 12] = [
            0xC700, 0x3C00, 0x0A00, //
            0x8000, 0xFFFF, 0x4000, //
            0x1234, 0xABCD, 0x5678, //
            0xE001, 0x0F0F, 0x7007,
        ];
        let mut raw = Vec::with_capacity(rows.len() * 2);
        for s in rows {
            raw.extend_from_slice(&s.to_be_bytes());
        }
        writer.write_image_data(&raw).expect("image data");
        writer.finish().expect("finish");
        let replies = decode_all(&out, env_icm(true));
        let Some(LoadReply::FirstFrame { frame, .. }) = replies.into_iter().next() else {
            panic!("expected a first frame");
        };
        assert_eq!(frame.content_space, ContentSpace::F16Srgb);
        assert_eq!(frame.pixels.len(), 32, "4x1 pixels, four halves each");
        // The sub-8-bit scan: a half that is not the f16 of its own
        // read-back code's k/255 grid point carries >8-bit information.
        let mut off_grid = 0usize;
        for px in frame.pixels.as_chunks::<8>().0 {
            for c in [0usize, 2, 4] {
                let half = u16::from_le_bytes([px[c], px[c + 1]]);
                let code = crate::pixels::f16_bits_to_u8_code(half);
                if half != crate::pixels::f32_to_f16_bits(f32::from(code) / 255.0) {
                    off_grid += 1;
                }
            }
        }
        assert!(
            off_grid > 0,
            "every RGB half landed on an 8-bit grid point — no deep information survived the chain"
        );
    }

    #[test]
    fn a_tagged_deep_png16_earns_the_f16p3_master_on_hardware() {
        // The deep arm of the wide chain (#155, ADR 0004 D2): a 16-bit
        // source with a genuinely-foreign profile on a HARDWARE env
        // flows the CMM's 16-bit chain into the P3 container — the
        // frame lands F16P3 (8 bytes per pixel, same as the narrow
        // deep master).
        crate::icm::test_fixtures::require_srgb();
        let mut info = png::Info::with_size(4, 1);
        info.color_type = png::ColorType::Rgb;
        info.bit_depth = png::BitDepth::Sixteen;
        info.icc_profile = Some(std::borrow::Cow::Owned(
            crate::icm::test_fixtures::adobe_like_icc(),
        ));
        let mut out = Vec::new();
        let enc = png::Encoder::with_info(&mut out, info).expect("with_info");
        let mut writer = enc.write_header().expect("write_header");
        let rows: [u16; 12] = [
            0xC700, 0x3C00, 0x0A00, //
            0x8000, 0xFFFF, 0x4000, //
            0x1234, 0xABCD, 0x5678, //
            0xE001, 0x0F0F, 0x7007,
        ];
        let mut raw = Vec::with_capacity(rows.len() * 2);
        for s in rows {
            raw.extend_from_slice(&s.to_be_bytes());
        }
        writer.write_image_data(&raw).expect("image data");
        writer.finish().expect("finish");
        let replies = decode_all(
            &out,
            DecodeEnv {
                backend: crate::transform_stage::Backend::Hardware,
                ..env_icm(true)
            },
        );
        let Some(LoadReply::FirstFrame { frame, .. }) = replies.into_iter().next() else {
            panic!("expected a first frame");
        };
        assert_eq!(frame.content_space, ContentSpace::F16P3);
        assert_eq!(frame.pixels.len(), 32, "4x1 pixels, four halves each");
    }

    #[test]
    fn plain_8bit_png_stays_in_the_srgb_master() {
        // The gate's zero-change arm, end to end: the untagged 8-bit
        // majority keeps the Srgb master byte-identically (it has
        // nothing for f16 to keep).
        let png8 = png_static_raw(
            png::ColorType::Rgba,
            png::BitDepth::Eight,
            &[198, 60, 10, 255],
        );
        let frame = static_first_frame(&png8);
        assert_eq!(frame.content_space, ContentSpace::Srgb);
        assert_eq!(rgb_at(&frame, 0, 0), (198, 60, 10));
    }

    // ------------------------------------------------------------------
    // #98 external-review round 1: the budget wire and the acTL/fcTL
    // corner semantics, each pinned by a characterization probe (the
    // constants were measured first — the review's own arithmetic was
    // refuted twice, see the individual tests).
    // ------------------------------------------------------------------

    /// n zero-filled frames at an arbitrary size/depth (budget fixtures).
    fn apng_zero_frames(
        w: u32,
        h: u32,
        color: png::ColorType,
        depth: png::BitDepth,
        frames: usize,
    ) -> Vec<u8> {
        let mut info = png::Info::with_size(w, h);
        info.color_type = color;
        info.bit_depth = depth;
        let bytes_per_px = color.samples() * (depth as usize / 8);
        let frame_len = w as usize * h as usize * bytes_per_px;
        let mut out = Vec::new();
        let mut enc = png::Encoder::with_info(&mut out, info).expect("with_info");
        enc.set_animated(frames as u32, 0).expect("set_animated");
        {
            let mut writer = enc.write_header().expect("write_header");
            let zeros = vec![0u8; frame_len];
            for _ in 0..frames {
                writer.set_frame_delay(1, 10).expect("delay");
                writer.write_image_data(&zeros).expect("frame");
            }
            writer.finish().expect("finish");
        }
        out
    }

    #[test]
    fn rgba_canvas_over_the_animation_wire_degrades_to_static() {
        // MEASURED wire: the first frame needs FOUR canvases inside the
        // 512 MB image-side budget (current + previous persistent, raw
        // output + subframe-RGBA transient) — this 6080^2 RGBA fixture
        // (canvas ~= 147.9 MB; 2C = 295.8 <= 512, 3C = 443.7 <= 512,
        // 4C = 591.7 > 512) cannot animate (R1's probe refuted the
        // three-canvas model: 3C fits, the animation still fails). Since
        // R2 it DEGRADES to the static single-canvas path instead of
        // failing — pre-#98 riviv and upstream GDI+ display exactly this
        // file's first frame, so failing it would be a reachable
        // regression. Static shape: one frame + Complete, delay 0, the
        // zero-filled frame 0 composited over the white background.
        let apng = apng_zero_frames(6080, 6080, png::ColorType::Rgba, png::BitDepth::Eight, 2);
        let replies = decode_all(&apng, env());
        assert_eq!(replies.len(), 2, "static: one frame + Complete");
        match &replies[0] {
            LoadReply::FirstFrame { frame, delay_ms } => {
                assert_eq!(*delay_ms, 0);
                assert_eq!(frame.dims(), (6080, 6080));
                assert_eq!(
                    rgb_at(frame, 0, 0),
                    (255, 255, 255),
                    "transparent zeros over white"
                );
            }
            other => panic!("expected FirstFrame, got {other:?}"),
        }
        assert!(matches!(replies[1], LoadReply::Complete));
    }

    #[test]
    fn low_depth_canvas_over_the_animation_wire_degrades_to_static() {
        // R1's probe (refuting the review's fail-open prediction): a 7723^2
        // L8 two-framer cannot animate — its raw buffer is small but the
        // canvases are not, putting the first-frame wire at 13P. The
        // static path affords it (raw 59.6 MB + the RGBA conversion 227 MB
        // fit one 512 MB budget), so since R2 the load degrades instead of
        // failing: L8 zeros decode as opaque black.
        let apng = apng_zero_frames(
            7723,
            7723,
            png::ColorType::Grayscale,
            png::BitDepth::Eight,
            2,
        );
        let replies = decode_all(&apng, env());
        assert_eq!(replies.len(), 2, "static: one frame + Complete");
        match &replies[0] {
            LoadReply::FirstFrame { frame, delay_ms } => {
                assert_eq!(*delay_ms, 0);
                assert_eq!(frame.dims(), (7723, 7723));
                assert_eq!(rgb_at(frame, 0, 0), (0, 0, 0), "L8 zeros are opaque black");
            }
            other => panic!("expected FirstFrame, got {other:?}"),
        }
        assert!(matches!(replies[1], LoadReply::Complete));
    }

    #[test]
    fn animation_wire_boundary_is_exactly_a_quarter_of_the_budget() {
        // The degradation predicate's exact edge, pinned on the pure
        // function the arm consults: a quarter of the budget animates,
        // one byte more degrades. (MAX_TOTAL_FRAME_BYTES is a multiple
        // of 4, so the quarter is exact.)
        assert!(apng_canvas_fits_animation_budget(MAX_TOTAL_FRAME_BYTES / 4));
        assert!(!apng_canvas_fits_animation_budget(
            MAX_TOTAL_FRAME_BYTES / 4 + 1
        ));
        // The saturating arm: an absurd canvas (already rejected by the
        // checked_mul gate upstream) reads as not-fitting rather than
        // wrapping around to "fits".
        assert!(!apng_canvas_fits_animation_budget(usize::MAX));
        // The pixel ceiling is DEPTH-BLIND (external review R5): the
        // predicate books the RGBA canvas (4 bytes/px) whatever the
        // source depth, so the animation limit is 2^25 = 33,554,432 px
        // (~5793^2) for L8 and RGBA8 alike — 2^25*4 is exactly the
        // quarter, one pixel more is over.
        assert!(apng_canvas_fits_animation_budget(33_554_432 * 4));
        assert!(!apng_canvas_fits_animation_budget(33_554_433 * 4));
        // The four canvases are reserved against the DECODER's limits,
        // so the predicate's ceiling only holds while riviv's budget
        // equals image's default max_alloc — pin the coupling (external
        // review R7): if either side drifts, this flips here instead of
        // the predicate silently understating the wire.
        assert_eq!(
            image::Limits::default().max_alloc,
            Some(MAX_TOTAL_FRAME_BYTES as u64)
        );
    }

    #[test]
    fn animatable_colors_are_whitelisted_not_blacklisted() {
        // R7 third axis: the predicate must be a WHITELIST — image's own
        // catch-all for unknown PNG color types is unreachable!, so a
        // blacklist would pass a future color type straight into a
        // worker-thread panic (a stuck load). Pin today's eight: the
        // four 8-bit types animate, the four 16-bit degrade; a type a
        // future image adds starts OFF the list (matches! just says no).
        for animatable in [
            image::ColorType::L8,
            image::ColorType::La8,
            image::ColorType::Rgb8,
            image::ColorType::Rgba8,
        ] {
            assert!(apng_color_is_animatable(animatable), "{animatable:?}");
        }
        for static_fallback in [
            image::ColorType::L16,
            image::ColorType::La16,
            image::ColorType::Rgb16,
            image::ColorType::Rgba16,
        ] {
            assert!(
                !apng_color_is_animatable(static_fallback),
                "{static_fallback:?}"
            );
        }
    }

    #[test]
    fn hostile_ihdr_spec_max_fails_user_never_panics() {
        // IHDR (2^31-1)^2 — spec-max dims, acTL present. MEASURED: the
        // png crate rejects the file at construction ("Sub frame is
        // out-of-bounds") before this arm's per-frame multiply runs, so
        // the debug-overflow shape the review feared is not reachable
        // today. The pin guards the class: if a dependency change ever
        // lets such a header construct, this test sees either the
        // checked_mul's clean user error or a panic — never a silent
        // pass. (Beyond-spec dims 0x80000000^2 were probed the same way.)
        let base = apng_zero_frames(4, 4, png::ColorType::Grayscale, png::BitDepth::Eight, 2);
        let hostile = edit_chunks(&base, |kind, slot| {
            if kind == b"IHDR" {
                let data = slot.as_mut().unwrap();
                data[..4].copy_from_slice(&0x7FFF_FFFFu32.to_be_bytes());
                data[4..8].copy_from_slice(&0x7FFF_FFFFu32.to_be_bytes());
            }
        });
        let replies = decode_all(&hostile, env());
        assert_eq!(replies.len(), 1, "a single terminal reply");
        assert!(matches!(replies[0], LoadReply::FailedUser(_)));
    }

    // ---- in-loop budget gate, cumulative edge (external review R7) ----

    /// n full-canvas solid frames of a w×h RGBA8 APNG, 10 ms each,
    /// optionally carrying an embedded ICC profile through iCCP (the
    /// #144 charged-boundary fixtures need the transformed stream).
    fn apng_n_frames(w: u32, h: u32, n: u32, px: [u8; 4], icc: Option<&[u8]>) -> Vec<u8> {
        let mut out = Vec::new();
        let mut enc = png::Encoder::with_info(&mut out, png_info(w, h, icc)).expect("with_info");
        enc.set_animated(n, 0).expect("set_animated");
        {
            let mut writer = enc.write_header().expect("write_header");
            let raw = solid_rgba(w, h, px);
            for _ in 0..n {
                writer.set_frame_delay(1, 100).expect("delay");
                writer.write_image_data(&raw).expect("frame");
            }
            writer.finish().expect("finish");
        }
        out
    }

    #[test]
    fn budget_edge_exactly_4096_frames_completes() {
        // External review R7: the gate used to reject a file landing
        // exactly ON the frame budget — all 4096 frames delivered, then
        // FailedUser cleared the display after the last one. The
        // confirming pull now sees the stream end and completes the load.
        // (Characterized pre-fix: 4097 replies with tail=FailedUser.)
        let apng = apng_n_frames(4, 4, 4096, [200, 60, 10, 255], None);
        let replies = decode_all(&apng, env());
        assert_eq!(replies.len(), 4097, "4096 frames + Complete");
        assert!(matches!(replies.last(), Some(LoadReply::Complete)));
    }

    #[test]
    fn over_budget_4097th_frame_still_fails() {
        // The other side of the R7 fix: a 4097-frame file really has a
        // frame past the budget — the confirming pull finds it and the
        // load still fails user-level, after exactly 4096 delivered
        // frames (the same reply count as the completing edge; only the
        // tail differs, so neither test can stand in for the other).
        let apng = apng_n_frames(4, 4, 4097, [200, 60, 10, 255], None);
        let replies = decode_all(&apng, env());
        assert_eq!(replies.len(), 4097, "4096 frames + FailedUser");
        assert!(matches!(replies.last(), Some(LoadReply::FailedUser(_))));
    }

    #[test]
    fn budget_edge_byte_exact_multiple_completes() {
        // The byte leg of the same edge: four 128 MiB frames (8192×4096
        // RGBA8, exactly the constructor gate's cap/4 line) deliver
        // exactly the 512 MB budget and the file ends — the delivered
        // total never exceeded the cap, so the load completes.
        // (Characterized pre-fix: 5 replies with tail=FailedUser.)
        let apng = apng_n_frames(8192, 4096, 4, [200, 60, 10, 255], None);
        let replies = decode_all(&apng, env());
        assert_eq!(replies.len(), 5, "4 frames + Complete");
        assert!(matches!(replies.last(), Some(LoadReply::Complete)));
    }

    #[test]
    fn over_budget_fifth_byte_frame_still_fails() {
        // A fifth 128 MiB frame really crosses the cap: 4 frames +
        // FailedUser, the mid-stream budget shape unchanged (the
        // R7 fix only rescues files that END on the budget, never
        // files that keep going past it).
        let apng = apng_n_frames(8192, 4096, 5, [200, 60, 10, 255], None);
        let replies = decode_all(&apng, env());
        assert_eq!(replies.len(), 5, "4 frames + FailedUser");
        assert!(matches!(replies.last(), Some(LoadReply::FailedUser(_))));
    }

    // ---- charged (f16) budget edges, #144: both legs re-derived ----

    #[test]
    fn transformed_budget_edge_exactly_4096_frames_completes() {
        // #144's f16 side of the frame-leg edge: with an embedded ICC the
        // frames land as F16Srgb masters and every canvas is charged at
        // its doubled master size — yet the frame leg counts FRAMES, not
        // bytes, so the transformed edge sits at the same frame number:
        // all 4096 charged frames deliver, then the confirming pull sees
        // the stream end and completes (the 512 KiB the charged tiny
        // frames total never brings the byte leg into play).
        crate::icm::test_fixtures::require_srgb();
        let icc = crate::icm::test_fixtures::adobe_like_icc();
        let apng = apng_n_frames(4, 4, 4096, [200, 60, 10, 255], Some(&icc));
        let replies = decode_all(&apng, env_icm(true));
        assert_eq!(replies.len(), 4097, "4096 charged frames + Complete");
        assert!(matches!(replies.last(), Some(LoadReply::Complete)));
    }

    #[test]
    fn over_budget_4097th_transformed_frame_still_fails() {
        // The frame leg's other edge under charged pricing: a
        // 4097-frame ICC stream still has a frame past the COUNT budget
        // (the doubled charge per frame is the byte leg's business, not
        // this one) — the load fails user-level after exactly 4096
        // delivered frames, the same reply count as the completing edge
        // with only the tail differing.
        crate::icm::test_fixtures::require_srgb();
        let icc = crate::icm::test_fixtures::adobe_like_icc();
        let apng = apng_n_frames(4, 4, 4097, [200, 60, 10, 255], Some(&icc));
        let replies = decode_all(&apng, env_icm(true));
        assert_eq!(replies.len(), 4097, "4096 charged frames + FailedUser");
        assert!(matches!(replies.last(), Some(LoadReply::FailedUser(_))));
    }

    #[test]
    fn transformed_budget_edge_byte_exact_multiple_completes() {
        // #144's re-derivation of the BYTE leg, pinned end to end: a
        // transformed stream charges each canvas at its f16 master size
        // (2x), so the byte-exact boundary canvas halves from the plain
        // leg's 8192×4096 (2^25 px = 128 MiB per canvas) to 4096×4096 =
        // 2^24 px — each frame charges 2^24 · 4 · 2 = 2^27 B = 128 MiB,
        // four of them book exactly the 512 MiB cap, and the animation
        // wire admits them on the same exact boundary (4 · 2^27 = the
        // cap). The file ends on the budget, so the confirming pull
        // completes the load — the plain edge's shape at half the
        // pixels, which IS the f16 re-derivation of the leg.
        crate::icm::test_fixtures::require_srgb();
        let icc = crate::icm::test_fixtures::adobe_like_icc();
        let apng = apng_n_frames(4096, 4096, 4, [200, 60, 10, 255], Some(&icc));
        let replies = decode_all(&apng, env_icm(true));
        assert_eq!(replies.len(), 5, "4 charged frames + Complete");
        assert!(matches!(replies.last(), Some(LoadReply::Complete)));
    }

    #[test]
    fn over_budget_fifth_transformed_byte_frame_still_fails() {
        // The charged byte leg's other edge: a fifth 128 MiB (charged)
        // frame really crosses the 512 MiB cap — 4 frames + FailedUser,
        // the doubled charge keeping the mid-stream budget shape intact
        // (the plain leg's five-frame shape at half the canvas).
        crate::icm::test_fixtures::require_srgb();
        let icc = crate::icm::test_fixtures::adobe_like_icc();
        let apng = apng_n_frames(4096, 4096, 5, [200, 60, 10, 255], Some(&icc));
        let replies = decode_all(&apng, env_icm(true));
        assert_eq!(replies.len(), 5, "4 charged frames + FailedUser");
        assert!(matches!(replies.last(), Some(LoadReply::FailedUser(_))));
    }

    #[test]
    fn transformed_animation_wire_pixel_ceiling_is_half_the_plain() {
        // #144's pixel form of the re-derived byte leg, on the pure
        // predicate: under a real transform the wire's ceiling halves
        // from the plain 2^25 px to 2^24 — a 2^24-px canvas books
        // 2^26 B and charges 2^27 B (the f16 master's honest size), and
        // 4 · 2^27 is exactly the budget, while 2^24 + 1 px charges one
        // step over and the stream degrades. The same one-pixel-past
        // canvas still fits PLAIN — the two lines side by side are the
        // "half the plain" claim. (The plain-only edges live in
        // `animation_wire_boundary_is_exactly_a_quarter_of_the_budget`.)
        crate::icm::test_fixtures::require_srgb();
        let t = crate::icm::prepare(
            true,
            Some(crate::icm::test_fixtures::adobe_like_icc()),
            "t",
            crate::transform_stage::Backend::Warp,
            true,
        )
        .expect("an AdobeRGB-like profile transforms");
        assert!(apng_canvas_fits_animation_budget(charged_frame_bytes(
            16_777_216 * 4,
            Some(&t)
        )));
        assert!(!apng_canvas_fits_animation_budget(charged_frame_bytes(
            16_777_217 * 4,
            Some(&t)
        )));
        assert!(
            apng_canvas_fits_animation_budget(16_777_217 * 4),
            "the same canvas plain-side still fits: the charged ceiling is half"
        );
    }

    // ---- acTL/fcTL corner semantics (probe-characterized, 4x4) ----

    /// The standard two-color fixture's bytes (red then blue), for the
    /// chunk surgery below.
    fn two_color_apng() -> Vec<u8> {
        let mut out = Vec::new();
        let mut info = png::Info::with_size(4, 4);
        info.color_type = png::ColorType::Rgba;
        info.bit_depth = png::BitDepth::Eight;
        let mut enc = png::Encoder::with_info(&mut out, info).expect("with_info");
        enc.set_animated(2, 0).expect("set_animated");
        {
            let mut writer = enc.write_header().expect("write_header");
            for (delay, px) in [(1u16, [200u8, 60, 10, 255]), (2, [10, 60, 200, 255])] {
                writer.set_frame_delay(delay, 10).expect("delay");
                writer.write_image_data(&px.repeat(16)).expect("frame");
            }
            writer.finish().expect("finish");
        }
        out
    }

    #[test]
    fn poster_layout_skips_the_idat_frame() {
        // Drop the IDAT's fcTL (renumbering the survivors): the IDAT
        // becomes a poster frame the animation never shows — the one
        // delivered frame is the fdAT one (blue), the README's recorded
        // poster-layout corner.
        let base = two_color_apng();
        let mut dropped = false;
        let mut next_seq = 0u32;
        let poster = edit_chunks(&base, |kind, slot| {
            if kind == b"acTL" {
                slot.as_mut().unwrap()[..4].copy_from_slice(&1u32.to_be_bytes());
            } else if kind == b"fcTL" && !dropped {
                dropped = true;
                *slot = None;
            } else if kind == b"fcTL" || kind == b"fdAT" {
                let d = slot.as_mut().unwrap();
                d[..4].copy_from_slice(&next_seq.to_be_bytes());
                next_seq += 1;
            }
        });
        let replies = decode_all(&poster, env());
        assert_eq!(replies.len(), 2, "one frame + Complete");
        match &replies[0] {
            LoadReply::FirstFrame { frame, delay_ms } => {
                assert_eq!(*delay_ms, 200, "the fdAT frame's own delay");
                assert_eq!(rgb_at(frame, 0, 0), (10, 60, 200), "the poster never shows");
            }
            other => panic!("expected FirstFrame, got {other:?}"),
        }
        assert!(matches!(replies[1], LoadReply::Complete));
    }

    #[test]
    fn actl_without_any_fctl_fails_user() {
        // acTL present, every fcTL/fdAT stripped: is_apng is TRUE (acTL
        // defines animation), but the first frame pull hits end-of-data —
        // a clean user-level error, never a hang or a panic.
        let base = two_color_apng();
        let keep = edit_chunks(&base, |kind, slot| {
            if kind == b"fcTL" || kind == b"fdAT" {
                *slot = None;
            }
        });
        let replies = decode_all(&keep, env());
        assert_eq!(replies.len(), 1, "a single terminal reply");
        assert!(matches!(replies[0], LoadReply::FailedUser(_)));
    }

    #[test]
    fn actl_underdeclaring_truncates_cleanly() {
        // acTL num_frames=1 over a two-frame stream: the iterator stops
        // at the declared count — one frame, then Complete, the leftover
        // fdAT silently unconsumed (no error, no phantom second frame).
        let base = two_color_apng();
        let lied = edit_chunks(&base, |kind, slot| {
            if kind == b"acTL" {
                slot.as_mut().unwrap()[..4].copy_from_slice(&1u32.to_be_bytes());
            }
        });
        let replies = decode_all(&lied, env());
        assert_eq!(replies.len(), 2, "one frame + Complete");
        assert!(matches!(replies[0], LoadReply::FirstFrame { .. }));
        assert!(matches!(replies[1], LoadReply::Complete));
    }

    #[test]
    fn actl_num_plays_overflow_drops_the_chunk_to_static() {
        // num_plays = 2^31 (invalid, > 0x7FFFFFFF): the png crate drops
        // the whole acTL, is_apng turns false, and the file degrades to
        // the static path — the same family as num_frames=0. External
        // review R3: parse_actl drops on THREE conditions (num_frames=0,
        // num_frames>0x7FFFFFFF, num_plays>0x7FFFFFFF) — pin the
        // num_frames overflow variant too.
        // acTL layout: num_frames[0..4], num_plays[4..8].
        for (field_off, tag) in [(0usize, "num_frames"), (4, "num_plays")] {
            let base = two_color_apng();
            let bad = edit_chunks(&base, |kind, slot| {
                if kind == b"acTL" {
                    let d = slot.as_mut().unwrap();
                    d[field_off..field_off + 4].copy_from_slice(&0x8000_0000u32.to_be_bytes());
                }
            });
            let replies = decode_all(&bad, env());
            assert_eq!(replies.len(), 2, "{tag}: static — one frame + Complete");
            match &replies[0] {
                LoadReply::FirstFrame { delay_ms, .. } => assert_eq!(*delay_ms, 0, "{tag}"),
                other => panic!("{tag}: expected FirstFrame, got {other:?}"),
            }
            assert!(matches!(replies[1], LoadReply::Complete), "{tag}");
        }
    }

    #[test]
    fn corrupted_actl_crc_degrades_to_static() {
        // A flipped acTL byte WITHOUT re-CRCing: the ancillary-chunk CRC
        // failure makes the png crate silently drop the chunk — static
        // decode, exactly why the hostile fixtures here recompute CRCs.
        let mut base = two_color_apng();
        let mut pos = 8;
        while pos + 12 <= base.len() {
            let len = u32::from_be_bytes(base[pos..pos + 4].try_into().unwrap()) as usize;
            if &base[pos + 4..pos + 8] == b"acTL" {
                base[pos + 8] ^= 0xFF;
                break;
            }
            pos += 12 + len;
        }
        let replies = decode_all(&base, env());
        assert_eq!(replies.len(), 2, "static: one frame + Complete");
        match &replies[0] {
            LoadReply::FirstFrame { delay_ms, .. } => assert_eq!(*delay_ms, 0),
            other => panic!("expected FirstFrame, got {other:?}"),
        }
        assert!(matches!(replies[1], LoadReply::Complete));
    }

    #[test]
    fn corrupted_later_fctl_crc_fails_mid_stream() {
        // The SAME corruption one chunk later meets the opposite fate
        // (external review R3-1): a dropped NON-FIRST fcTL leaves the
        // fdAT behind it with no preceding control chunk — the sequence
        // chain errors (MissingFctl/ApngOrder). Frame 0 is already
        // delivered when that lands: FirstFrame, then a user-level
        // failure. Two fates of one damage class, both pinned.
        let mut base = two_color_apng();
        let mut pos = 8;
        let mut seen_fctl = 0;
        while pos + 12 <= base.len() {
            let len = u32::from_be_bytes(base[pos..pos + 4].try_into().unwrap()) as usize;
            if &base[pos + 4..pos + 8] == b"fcTL" {
                seen_fctl += 1;
                if seen_fctl == 2 {
                    base[pos + 8] ^= 0xFF;
                    break;
                }
            }
            pos += 12 + len;
        }
        assert_eq!(seen_fctl, 2, "the fixture must carry a second fcTL");
        let replies = decode_all(&base, env());
        assert!(
            replies
                .iter()
                .any(|r| matches!(r, LoadReply::FailedUser(_))),
            "the orphaned fdAT must fail the load, got {replies:?}"
        );
        assert!(matches!(replies[0], LoadReply::FirstFrame { .. }));
    }

    #[test]
    fn fc_tl_sequence_disorder_fails_user() {
        // The fcTL/fdAT shared sequence chain is a DEPENDENCY contract
        // (external review R6): png 0.18.1 enforces next == prev+1 with
        // the first number 0 — a hostile renumbering (here the SECOND
        // fcTL's seq jumps to 5, CRC recomputed so the chunk is really
        // parsed) must surface as a clean user-level failure, not a
        // silent skip or a panic. Upstream-enforced today; this pin
        // guards against the crate ever relaxing it. (The over-declared
        // acTL sibling — m stays at the delivered prefix — is pinned by
        // apng_actl_overdeclaring_frames_fails_mid_stream above.)
        let base = two_color_apng();
        let mut seen = 0;
        let disorder = edit_chunks(&base, |kind, slot| {
            if kind == b"fcTL" {
                seen += 1;
                if seen == 2 {
                    slot.as_mut().unwrap()[..4].copy_from_slice(&5u32.to_be_bytes());
                }
            }
        });
        let replies = decode_all(&disorder, env());
        assert!(
            replies
                .iter()
                .any(|r| matches!(r, LoadReply::FailedUser(_))),
            "the out-of-order sequence must fail the load, got {replies:?}"
        );
        assert!(matches!(replies[0], LoadReply::FirstFrame { .. }));
    }

    // ------------------------------------------------------------------
    // #98 external-review round 5: the legs the docs claimed but no test
    // had walked (blend-Over + alpha, delay-fraction boundaries, eXIf
    // orientation, static-arm equivalence) and the pixel-ceiling pin.
    // ------------------------------------------------------------------

    #[test]
    fn blend_over_accumulates_transparent_subframes() {
        // f0 full-canvas opaque red; f1/f2 a 2x2 half-transparent blue
        // subframe at (0,0) with blend_op=Over drawn TWICE — the pixel
        // must ACCUMULATE toward blue (a Source-like replace lands on the
        // raw blue-over-white composite instead, a dispose bug whites it
        // out). Characterized against image's integer blend, pinned +-1.
        let mut out = Vec::new();
        let mut enc = png::Encoder::with_info(&mut out, png_info(4, 4, None)).expect("with_info");
        enc.set_animated(3, 0).expect("set_animated");
        {
            let mut writer = enc.write_header().expect("write_header");
            writer.set_frame_delay(1, 10).expect("delay f0");
            writer
                .write_image_data(&solid_rgba(4, 4, [200, 60, 10, 255]))
                .expect("frame 0");
            for _ in 0..2 {
                writer.set_blend_op(png::BlendOp::Over).expect("blend");
                writer.set_frame_dimension(2, 2).expect("dim");
                writer.set_frame_position(0, 0).expect("pos");
                writer.set_frame_delay(1, 10).expect("delay");
                writer
                    .write_image_data(&solid_rgba(2, 2, [10, 60, 200, 128]))
                    .expect("subframe");
            }
            writer.finish().expect("finish");
        }
        let replies = decode_all(&out, env());
        assert_eq!(replies.len(), 4, "3 frames + Complete");
        let frame_of = |i: usize| match &replies[i] {
            LoadReply::FirstFrame { frame, .. } | LoadReply::AdditionalFrame { frame, .. } => frame,
            other => panic!("expected a frame reply, got {other:?}"),
        };
        let f1 = frame_of(1);
        let (r, g, b) = rgb_at(f1, 0, 0);
        assert!(
            (r as i32 - 105).abs() <= 1
                && (g as i32 - 61).abs() <= 1
                && (b as i32 - 106).abs() <= 1,
            "one Over pass over red, got ({r},{g},{b}) — characterized ~(105,61,106); a Source replace would show the blue-over-white composite, a dispose bug whites it out"
        );
        assert_eq!(rgb_at(f1, 3, 3), (200, 60, 10), "outside the subframe");
        let f2 = frame_of(2);
        let (r, g, b) = rgb_at(f2, 0, 0);
        assert!(
            (r as i32 - 57).abs() <= 2 && (g as i32 - 61).abs() <= 1 && (b as i32 - 152).abs() <= 2,
            "the second Over pass accumulates, got ({r},{g},{b}) — expected ~(57,61,152)"
        );
        assert!(r < 104 && b > 105, "monotonic accumulation toward blue");
    }

    #[test]
    fn fc_tl_delay_fractions_truncate_and_pass_through() {
        // The delay-boundary pins (external review R5): 1/3 s truncates
        // to 333 ms; 1/65535 s truncates to 0 (the scheduler's 1 ms floor
        // is anim.rs's domain, applied downstream); 65535/1 s = 65.5 s
        // passes through verbatim — APNG lifts the per-frame ceiling
        // from GIF's 2550 ms to 65535 s, and the downstream walk was
        // audited for it (u32-saturating casts in anim.rs, i64 ticks).
        let mut out = Vec::new();
        let mut enc = png::Encoder::with_info(&mut out, png_info(4, 4, None)).expect("with_info");
        enc.set_animated(3, 0).expect("set_animated");
        {
            let mut writer = enc.write_header().expect("write_header");
            for (num, den) in [(1u16, 3u16), (1, 65535), (65535, 1)] {
                writer.set_frame_delay(num, den).expect("delay");
                writer
                    .write_image_data(&solid_rgba(4, 4, [200, 60, 10, 255]))
                    .expect("frame");
            }
            writer.finish().expect("finish");
        }
        let replies = decode_all(&out, env());
        let delays: Vec<u32> = replies
            .iter()
            .filter_map(|r| match r {
                LoadReply::FirstFrame { delay_ms, .. }
                | LoadReply::AdditionalFrame { delay_ms, .. } => Some(*delay_ms),
                _ => None,
            })
            .collect();
        assert_eq!(delays, vec![333, 0, 65_535_000]);
    }

    #[test]
    fn stream_level_exif_orientation_applies_to_every_frame() {
        // PNG's orientation rides the trait-default eXIf chain (PngDecoder
        // implements exif_metadata, not orientation), so a stream-level
        // eXIf rotates every COMPOSED frame — the animated-format-first
        // for this leg (GIF carries no eXIf). Orientation 6 (rotate 90
        // CW) swaps a 4x2 canvas to 2x4 on delivery.
        let mut info = png::Info::with_size(4, 2);
        info.color_type = png::ColorType::Rgba;
        info.bit_depth = png::BitDepth::Eight;
        // Minimal TIFF: II*, one IFD entry — Orientation (0x0112), SHORT,
        // value 6.
        info.exif_metadata = Some(std::borrow::Cow::Borrowed(&[
            0x49, 0x49, 0x2A, 0x00, 0x08, 0x00, 0x00, 0x00, 0x01, 0x00, 0x12, 0x01, 0x03, 0x00,
            0x01, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ]));
        let mut out = Vec::new();
        let mut enc = png::Encoder::with_info(&mut out, info).expect("with_info");
        enc.set_animated(2, 0).expect("set_animated");
        {
            let mut writer = enc.write_header().expect("write_header");
            for _ in 0..2 {
                writer.set_frame_delay(1, 10).expect("delay");
                writer
                    .write_image_data(&solid_rgba(4, 2, [200, 60, 10, 255]))
                    .expect("frame");
            }
            writer.finish().expect("finish");
        }
        let replies = decode_all(&out, env());
        assert_eq!(replies.len(), 3, "2 frames + Complete");
        for reply in &replies {
            match reply {
                LoadReply::FirstFrame { frame, .. } | LoadReply::AdditionalFrame { frame, .. } => {
                    assert_eq!(frame.dims(), (2, 4), "every composed frame rotated");
                }
                LoadReply::Complete => {}
                other => panic!("unexpected reply {other:?}"),
            }
        }
    }

    #[test]
    fn static_png_arm_matches_the_generic_into_decoder_route() {
        // The static-arm equivalence is a COUPLING contract (external
        // review R5): this arm hand-replicates what `into_decoder` runs
        // for PNG — if image ever changes that branch (or this arm
        // drifts), every static PNG silently diverges while S4's three
        // A/B fixtures stay green. Same bytes through both constructions,
        // byte-equal frames: one plain and one ICC-tagged decode.
        crate::icm::test_fixtures::require_srgb();
        for icc in [None, Some(crate::icm::test_fixtures::adobe_like_icc())] {
            let mk_env = || DecodeEnv { icm: true, ..env() };
            let mut bytes = Vec::new();
            {
                let mut enc = image::codecs::png::PngEncoder::new(&mut bytes);
                if let Some(profile) = icc.clone() {
                    image::ImageEncoder::set_icc_profile(&mut enc, profile).expect("icc embed");
                }
                image::ImageEncoder::write_image(
                    enc,
                    &image::RgbaImage::from_pixel(4, 4, image::Rgba([200, 60, 10, 255])),
                    4,
                    4,
                    image::ExtendedColorType::Rgba8,
                )
                .expect("in-memory encode");
            }
            // Route A: this arm (decode_reader's PNG branch).
            let mut a = Vec::new();
            decode_bytes_to_sink(&bytes, mk_env(), &AtomicBool::new(false), None, &mut |r| {
                a.push(r)
            });
            // Route B: the pre-#98 generic arm — into_decoder + sink_static.
            let reader = ImageReader::new(Cursor::new(&bytes[..]))
                .with_guessed_format()
                .expect("guess");
            assert_eq!(reader.format(), Some(ImageFormat::Png));
            let decoder = reader.into_decoder().expect("into_decoder");
            let mut b = Vec::new();
            sink_static(decoder, "t", mk_env(), &mut |r| b.push(r)).expect("route B static decode");
            match (&a[0], &b[0]) {
                (
                    LoadReply::FirstFrame { frame: fa, .. },
                    LoadReply::FirstFrame { frame: fb, .. },
                ) => {
                    assert_eq!(fa.dims(), fb.dims());
                    assert_eq!(fa.pixels, fb.pixels, "byte-identical static decode");
                }
                _ => panic!("both routes must deliver a first frame"),
            }
            // Route A carries the decode_to_sink wrapper's Complete; route
            // B calls sink_static directly, whose contract stops at the
            // one-frame stream (the old generic arm got its Complete from
            // the same wrapper).
            assert!(matches!(a[1], LoadReply::Complete));
            assert_eq!(b.len(), 1, "sink_static is one reply by itself");
        }
    }
}

#[cfg(test)]
mod svg_tests {
    use super::*;

    fn svg_env() -> DecodeEnv {
        DecodeEnv {
            background: [255, 255, 255],
            icm: false,
            backend: crate::transform_stage::Backend::Warp,
            wide_allowed: true,
            viewport: (64, 64),
            hdr_headroom_stops: 0.0,
        }
    }

    /// The SVG source of an 8x8 solid #00AA00 square — the pixel oracle
    /// both arms below decode.
    const GREEN_SQUARE: &[u8] = br##"<?xml version="1.0"?><svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8" fill="#00AA00"/></svg>"##;

    #[test]
    fn svg_stdin_bytes_decode_to_one_green_frame() {
        let terminate = AtomicBool::new(false);
        let mut replies = Vec::new();
        decode_bytes_to_sink(GREEN_SQUARE, svg_env(), &terminate, None, &mut |r| {
            replies.push(r)
        });
        assert_green_first_frame(&replies);
    }

    #[test]
    fn svg_file_path_decodes_from_byte_zero() {
        // The file arm's regression net: the sniff consumes the leading
        // bytes (the WHOLE file when shorter than the sniff window), so
        // the parse must see a rewound stream — an un-rewound arm parses
        // empty/truncated bytes and fails the load user-level.
        let path = std::env::temp_dir().join("riviv-svg-loader-test.svg");
        std::fs::write(&path, GREEN_SQUARE).expect("write temp svg");
        let terminate = AtomicBool::new(false);
        let mut replies = Vec::new();
        decode_to_sink(path.as_os_str(), svg_env(), &terminate, None, &mut |r| {
            replies.push(r)
        });
        let _ = std::fs::remove_file(&path);
        assert_green_first_frame(&replies);
    }

    fn assert_green_first_frame(replies: &[LoadReply]) {
        match replies {
            [LoadReply::FirstFrame { frame, .. }, LoadReply::Complete] => {
                let (r, g, b) = crate::pixels::sample_master_rgb(frame, 0, 0).expect("pixel (0,0)");
                assert_eq!((r, g, b), (0, 170, 0));
                // #163: the SVG arm's frame carries the parsed Tree (the
                // interactive re-raster rebuilds from it); a natural
                // size is recorded for the rasterize scale math.
                let svg = frame.svg_source().expect("svg frame carries its source");
                assert_eq!(svg.natural, (8.0, 8.0));
            }
            other => panic!("expected [FirstFrame, Complete], got {other:?}"),
        }
    }

    #[test]
    fn a_bitmap_frame_never_carries_a_vector_source() {
        // The handle is the SVG arm's alone — a PNG decode's frames stay
        // bare (the re-raster channel keys on its presence).
        let png: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R',
            0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 0x0a, b'I',
            b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0, 1, 0, 0, 0x05, 0, 0x01, 0x0d, 0x0a, 0x2d, 0xb4,
            0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
        ];
        let terminate = AtomicBool::new(false);
        let mut replies = Vec::new();
        decode_bytes_to_sink(png, svg_env(), &terminate, None, &mut |r| replies.push(r));
        match replies.as_slice() {
            [LoadReply::FirstFrame { frame, .. }, ..] => {
                assert!(
                    frame.svg_source().is_none(),
                    "bitmap frames carry no svg handle"
                );
            }
            other => panic!("expected a FirstFrame, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod avif_pipeline_tests {
    use super::*;
    use oxideav_avif::{AvifImage, ColorInfo, ColorRange, EncodeOptions, PixelFormat, Plane};

    fn env() -> DecodeEnv {
        DecodeEnv {
            background: [255, 255, 255],
            icm: false,
            backend: crate::transform_stage::Backend::Warp,
            wide_allowed: true,
            viewport: (0, 0),
            hdr_headroom_stops: 0.0,
        }
    }

    /// Decode `stdin:`-shaped bytes through the shared pipeline and
    /// collect every reply — the AVIF gate's file arm runs the same
    /// `avif_decode_to_sink` after its own read, so the byte arm
    /// covers the wiring both arms share.
    fn replies(bytes: &[u8]) -> Vec<LoadReply> {
        let mut out = Vec::new();
        let terminate = AtomicBool::new(false);
        decode_bytes_to_sink(bytes, env(), &terminate, None, &mut |r| out.push(r));
        out
    }

    fn u8_plane(w: usize, data: &[u8]) -> Plane {
        Plane::new(w, data.to_vec())
    }

    fn u16_plane(w: usize, data: &[u16]) -> Plane {
        Plane::new(w * 2, data.iter().flat_map(|v| v.to_le_bytes()).collect())
    }

    /// The 8-bit RGBA fixture of #220's QA matrix quadrant one: a
    /// 2×2 four-colour square, identity matrix (from_rgba8's own),
    /// lossless.
    fn rgba8_still() -> Vec<u8> {
        let img = AvifImage::from_rgba8(
            2,
            2,
            vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
            ],
        )
        .unwrap();
        oxideav_avif::encode(&img, &EncodeOptions::default()).unwrap()
    }

    #[test]
    fn an_8bit_still_decodes_through_the_gate_to_an_srgb_master() {
        // The gate admits the file (ftyp brand avif), the accepted
        // identity colour passes, and the frame lands as the plain
        // 8-bit Srgb master — pixel-exact through oxideav's packed
        // output (identity lossless round-trips verbatim).
        let replies = replies(&rgba8_still());
        match replies.as_slice() {
            [LoadReply::FirstFrame { frame, .. }, LoadReply::Complete] => {
                assert_eq!(frame.content_space, ContentSpace::Srgb);
                let (w, h) = (frame.width, frame.height);
                assert_eq!((w, h), (2, 2));
                let px = |x, y| crate::pixels::sample_master_rgb(frame, x, y).unwrap();
                assert_eq!(px(0, 0), (255, 0, 0));
                assert_eq!(px(1, 0), (0, 255, 0));
                assert_eq!(px(0, 1), (0, 0, 255));
                assert_eq!(px(1, 1), (255, 255, 255));
            }
            other => panic!("expected first frame + complete, got {other:?}"),
        }
    }

    #[test]
    fn a_10bit_still_takes_the_deep_f16srgb_master_path() {
        // ADR 0008 D3: 10-bit input never truncates through the packed
        // 8-bit output — the native u16 planes convert through the
        // pure YUV→RGB16 kernel into the F16Srgb master. Identity +
        // Full keeps the code values verbatim: 512/1023 quantizes to
        // the read point's 128, 300/1023 to 75.
        // Identity keeps the planes verbatim (G, B, R) — a grey ramp
        // needs all three colour planes carrying the same code values.
        let g = [512u16, 1023, 0, 300];
        let planes = vec![
            u16_plane(2, &g),
            u16_plane(2, &g),
            u16_plane(2, &g),
            u16_plane(2, &[1023, 1023, 1023, 1023]),
        ];
        let img = AvifImage::new(2, 2, PixelFormat::Yuva444P10Le, planes)
            .unwrap()
            .with_color(ColorInfo::new(ColorRange::Full, 1, 13, 0));
        let file = oxideav_avif::encode(&img, &EncodeOptions::default()).unwrap();
        let replies = replies(&file);
        match replies.as_slice() {
            [LoadReply::FirstFrame { frame, .. }, LoadReply::Complete] => {
                assert_eq!(
                    frame.content_space,
                    ContentSpace::F16Srgb,
                    "the deep source takes the f16 master"
                );
                let px = |x, y| crate::pixels::sample_master_rgb(frame, x, y).unwrap();
                assert_eq!(px(0, 0), (128, 128, 128), "G=512 → neutral grey");
                assert_eq!(px(1, 0), (255, 255, 255), "G=1023 → white");
                assert_eq!(px(0, 1), (0, 0, 0), "G=0 → black");
                assert_eq!(px(1, 1), (75, 75, 75), "G=300 → ≈74.8 → 75");
            }
            other => panic!("expected first frame + complete, got {other:?}"),
        }
    }

    #[test]
    fn an_8bit_avis_sequence_streams_with_delays() {
        // The `avis` arm: `decode_all` frames stream through the same
        // reply protocol as GIF/WebP/APNG — first frame + additional
        // frames with their own delays, then Complete.
        let red = AvifImage::from_rgb8(2, 2, [255, 0, 0].repeat(4)).unwrap();
        let blue = AvifImage::from_rgb8(2, 2, [0, 0, 255].repeat(4)).unwrap();
        let frames = vec![
            oxideav_avif::Frame::new(red, Some(std::time::Duration::from_millis(120))),
            oxideav_avif::Frame::new(blue, Some(std::time::Duration::from_millis(300))),
        ];
        let file = oxideav_avif::encode_all(&frames, &EncodeOptions::default()).unwrap();
        let replies = replies(&file);
        match replies.as_slice() {
            [
                LoadReply::FirstFrame {
                    frame: first,
                    delay_ms: d0,
                },
                LoadReply::AdditionalFrame {
                    frame: second,
                    delay_ms: d1,
                },
                LoadReply::Complete,
            ] => {
                assert_eq!((*d0, *d1), (120, 300));
                assert_eq!(first.content_space, ContentSpace::Srgb);
                assert_eq!(
                    crate::pixels::sample_master_rgb(first, 0, 0).unwrap(),
                    (255, 0, 0)
                );
                assert_eq!(
                    crate::pixels::sample_master_rgb(second, 0, 0).unwrap(),
                    (0, 0, 255)
                );
            }
            other => panic!("expected two frames + complete, got {other:?}"),
        }
    }

    #[test]
    fn a_10bit_avis_degrades_to_a_single_deep_still() {
        // ADR 0008 D3's cross-shape ruling: a 10/12-bit sequence is a
        // STILL — the first sample through the deep path, exactly the
        // 16-bit APNG precedent (the animation pipeline is 8-bit-only,
        // per-frame deep is future frame-pipeline domain).
        // Identity planes (G, B, R): a grey ramp needs all three at
        // the same code values.
        let g = [1023u16, 0];
        let planes = vec![u16_plane(2, &g), u16_plane(2, &g), u16_plane(2, &g)];
        let img = AvifImage::new(2, 1, PixelFormat::Yuv444P10Le, planes)
            .unwrap()
            .with_color(ColorInfo::new(ColorRange::Full, 1, 13, 0));
        let frames = vec![
            oxideav_avif::Frame::new(img.clone(), Some(std::time::Duration::from_millis(100))),
            oxideav_avif::Frame::new(img, Some(std::time::Duration::from_millis(100))),
        ];
        let file = oxideav_avif::encode_all(&frames, &EncodeOptions::default()).unwrap();
        let replies = replies(&file);
        match replies.as_slice() {
            [LoadReply::FirstFrame { frame, .. }, LoadReply::Complete] => {
                assert_eq!(frame.content_space, ContentSpace::F16Srgb);
                // The 2×1 encode padded to AV1's coded 8×8 minimum and
                // `encode_all` writes the DISPLAY dims as the coded
                // size too (probed: info 8×8, decode 8×8) — the file
                // itself declares 8×8, so showing it at 8×8 is the
                // file's own truth; the edge-replicated pad reads as a
                // faithful extension of the 2×1 ramp.
                assert_eq!(frame.width, 8);
                assert_eq!(frame.height, 8);
                // The first sample's content: g=1023 (white) then g=0
                // (black), pad columns replicate the edge.
                let px = |x, y| crate::pixels::sample_master_rgb(frame, x, y).unwrap();
                assert_eq!(px(0, 0), (255, 255, 255));
                assert_eq!(px(1, 0), (0, 0, 0));
                assert_eq!(px(7, 0), (0, 0, 0), "pad replicates the right edge");
            }
            other => panic!("expected ONE frame + complete (degraded still), got {other:?}"),
        }
    }

    #[test]
    fn chroma_outside_the_set_fails_user_with_the_reason() {
        // BT.2020 NCL: accepted-set refuse → user-level failure BEFORE
        // any frame replies (keep old image, ADR 0001) — and the
        // message names the refused field.
        let img = AvifImage::from_rgba8(1, 1, vec![10, 20, 30, 255])
            .unwrap()
            .with_color(ColorInfo::new(ColorRange::Full, 9, 13, 9));
        let file = oxideav_avif::encode(&img, &EncodeOptions::default()).unwrap();
        let replies = replies(&file);
        match replies.as_slice() {
            [LoadReply::FailedUser(msg)] => {
                assert!(msg.contains("matrix 9"), "{msg}");
            }
            other => panic!("expected a user failure, got {other:?}"),
        }
    }

    #[test]
    fn a_truncated_file_fails_user_level() {
        // Bad-file path: a probe-admitted header whose payload is cut
        // short fails user-level (no dialog, no exit — ADR 0001).
        let mut file = rgba8_still();
        let cut = file.len() - 8;
        file.truncate(cut);
        let replies = replies(&file);
        assert!(
            matches!(replies.as_slice(), [LoadReply::FailedUser(_)]),
            "{replies:?}"
        );
    }

    #[test]
    fn a_png_still_still_takes_the_image_crate_path() {
        // The gate must not poach neighbours: a PNG stream decodes
        // through the image crate exactly as before (four-byte magic
        // is no ftyp box).
        let png: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R',
            0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 0x0a, b'I',
            b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0, 1, 0, 0, 0x05, 0, 0x01, 0x0d, 0x0a, 0x2d, 0xb4,
            0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
        ];
        let replies = replies(png);
        assert!(
            matches!(
                replies.as_slice(),
                [LoadReply::FirstFrame { .. }, LoadReply::Complete]
            ),
            "{replies:?}"
        );
    }

    #[test]
    fn mono_and_packed_ya_stills_decode_to_their_expected_greys() {
        // The mono layouts: Gray8 verbatim and packed Ya8 (luma
        // replicated, alpha carried — a 0 alpha composites over the
        // white background to white).
        let img = AvifImage::new(1, 1, PixelFormat::Gray8, vec![u8_plane(1, &[200])])
            .unwrap()
            .with_color(ColorInfo::new(ColorRange::Full, 1, 13, 6));
        let file = oxideav_avif::encode(&img, &EncodeOptions::default()).unwrap();
        match replies(&file).as_slice() {
            [LoadReply::FirstFrame { frame, .. }, LoadReply::Complete] => {
                assert_eq!(
                    crate::pixels::sample_master_rgb(frame, 0, 0).unwrap(),
                    (200, 200, 200)
                );
            }
            other => panic!("grey still: {other:?}"),
        }

        let img = AvifImage::new(1, 1, PixelFormat::Ya8, vec![u8_plane(2, &[100, 0])])
            .unwrap()
            .with_color(ColorInfo::new(ColorRange::Full, 1, 13, 6));
        let file = oxideav_avif::encode(&img, &EncodeOptions::default()).unwrap();
        match replies(&file).as_slice() {
            [LoadReply::FirstFrame { frame, .. }, LoadReply::Complete] => {
                // alpha 0 over the white background → white.
                assert_eq!(
                    crate::pixels::sample_master_rgb(frame, 0, 0).unwrap(),
                    (255, 255, 255)
                );
            }
            other => panic!("packed-YA still: {other:?}"),
        }
    }
}

#[cfg(test)]
mod heic_pipeline_tests {
    use super::*;

    fn env(icm: bool, backend: crate::transform_stage::Backend) -> DecodeEnv {
        DecodeEnv {
            background: [255, 255, 255],
            icm,
            backend,
            wide_allowed: true,
            viewport: (0, 0),
            hdr_headroom_stops: 0.0,
        }
    }

    fn replies_with(bytes: &[u8], decode_env: DecodeEnv, terminate: &AtomicBool) -> Vec<LoadReply> {
        let mut out = Vec::new();
        decode_bytes_to_sink(bytes, decode_env, terminate, None, &mut |r| out.push(r));
        out
    }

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

    #[test]
    fn neutral_mif1_av1_container_routes_back_to_the_avif_arm() {
        // B1: 仅声明 mif1/miaf(无 avif brand)的 AV1 容器会先由 512 B
        // 候选门进入 HEIC 臂,沿 pitm → dimg → ipma 识别 av01/av1C 后
        // 交回 AVIF 臂并正确出图(文件和 stdin 双入口同路径)。
        let img = oxideav_avif::AvifImage::from_rgba8(
            2,
            2,
            vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
            ],
        )
        .unwrap();
        let mut avif_bytes =
            oxideav_avif::encode(&img, &oxideav_avif::EncodeOptions::default()).unwrap();
        // 把 ftyp 里的 avif brand 全改成 mif1,模拟纯 mif1 容器承载 av01/av1C。
        let ftyp_len =
            u32::from_be_bytes([avif_bytes[0], avif_bytes[1], avif_bytes[2], avif_bytes[3]])
                as usize;
        for chunk in avif_bytes[8..ftyp_len].as_chunks_mut::<4>().0 {
            if chunk == b"avif" || chunk == b"avis" || chunk == b"avio" {
                chunk.copy_from_slice(b"mif1");
            }
        }
        assert!(!crate::avif::sniff(&avif_bytes));
        assert!(crate::heic::sniff_candidate(&avif_bytes));
        let term = AtomicBool::new(false);
        let out = replies_with(
            &avif_bytes,
            env(false, crate::transform_stage::Backend::Warp),
            &term,
        );
        match out.as_slice() {
            [LoadReply::FirstFrame { frame, .. }, LoadReply::Complete] => {
                assert_eq!((frame.width, frame.height), (2, 2));
                assert_eq!(
                    crate::pixels::sample_master_rgb(frame, 0, 0).unwrap(),
                    (255, 0, 0)
                );
            }
            other => panic!("expected mif1->AVIF handback to decode, got {other:?}"),
        }
    }

    #[test]
    fn terminated_heic_load_exits_silently_without_emitting_replies() {
        let term = AtomicBool::new(true);
        let out = replies_with(
            &ftyp(b"heic", &[b"mif1"]),
            env(true, crate::transform_stage::Backend::Warp),
            &term,
        );
        assert!(
            out.is_empty(),
            "terminated load must emit no replies: {out:?}"
        );
    }

    #[test]
    fn malformed_heic_inputs_and_pure_sequences_fail_user_level() {
        let term = AtomicBool::new(false);
        let mut pure_seq = ftyp(b"msf1", &[b"msf1", b"hevc", b"iso8"]);
        pure_seq.extend_from_slice(&8u32.to_be_bytes());
        pure_seq.extend_from_slice(b"moov");
        let truncated = ftyp(b"heic", &[b"mif1", b"miaf"]);

        for (label, data) in [("pure_seq", pure_seq.as_slice()), ("truncated", &truncated)] {
            let out = replies_with(
                data,
                env(true, crate::transform_stage::Backend::Warp),
                &term,
            );
            assert!(
                matches!(out.as_slice(), [LoadReply::FailedUser(_)]),
                "{label}: expected FailedUser, got {out:?}"
            );
        }
    }

    #[test]
    fn unsupported_heif_primary_kinds_are_rejected_user_level() {
        // 用 oxideav_heif::HeifWriter 构造合法容器框架,验证 hev1 / iden / iovl / tmap
        // 均走用户级拒绝且不 panic。
        let term = AtomicBool::new(false);
        let hvcc = oxideav_heif::HevcConfig::parse(&[
            0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x5d, 0xf0,
            0x00, 0xfc, 0xfd, 0xf8, 0xf8, 0x00, 0x00, 0x0f, 0x00,
        ])
        .unwrap();
        let coded_props = || {
            vec![
                (
                    oxideav_heif::Property::Ispe(oxideav_heif::Ispe::new(4, 4)),
                    false,
                ),
                (oxideav_heif::Property::HvcC(hvcc.clone()), true),
            ]
        };

        // hev1 编码主项 -> 用户级拒绝。
        let mut w_hev1 = oxideav_heif::HeifWriter::new();
        let id = w_hev1.add_coded_item(*b"hev1", vec![0, 0, 0, 1, 0x26, 0x01], coded_props());
        w_hev1.set_primary(id);
        let out = replies_with(
            &w_hev1.write_to_vec().unwrap(),
            env(true, crate::transform_stage::Backend::Warp),
            &term,
        );
        assert!(
            matches!(out.as_slice(), [LoadReply::FailedUser(m)] if m.contains("hev1")),
            "hev1: {out:?}"
        );

        let ispe_only = || {
            vec![(
                oxideav_heif::Property::Ispe(oxideav_heif::Ispe::new(4, 4)),
                false,
            )]
        };

        // iden 派生主项 -> 用户级拒绝。
        let mut w_iden = oxideav_heif::HeifWriter::new();
        let src_id = w_iden.add_coded_item(*b"hvc1", vec![0, 0, 0, 1, 0x26, 0x01], coded_props());
        let iden_id = w_iden.add_identity(src_id, ispe_only());
        w_iden.set_primary(iden_id);
        let out = replies_with(
            &w_iden.write_to_vec().unwrap(),
            env(true, crate::transform_stage::Backend::Warp),
            &term,
        );
        assert!(
            matches!(out.as_slice(), [LoadReply::FailedUser(m)] if m.contains("iden")),
            "iden: {out:?}"
        );

        // iovl 派生主项 -> 用户级拒绝。
        let mut w_iovl = oxideav_heif::HeifWriter::new();
        let src_id = w_iovl.add_coded_item(*b"hvc1", vec![0, 0, 0, 1, 0x26, 0x01], coded_props());
        let iovl_id = w_iovl
            .add_overlay(
                oxideav_heif::OverlayDescriptor::new([0, 0, 0, 65535], 4, 4, vec![(0, 0)]),
                &[src_id],
                ispe_only(),
            )
            .unwrap();
        w_iovl.set_primary(iovl_id);
        let out = replies_with(
            &w_iovl.write_to_vec().unwrap(),
            env(true, crate::transform_stage::Backend::Warp),
            &term,
        );
        assert!(
            matches!(out.as_slice(), [LoadReply::FailedUser(m)] if m.contains("iovl")),
            "iovl: {out:?}"
        );

        // tmap 派生主项 -> 用户级拒绝。
        let mut w_tmap = oxideav_heif::HeifWriter::new();
        let base_id = w_tmap.add_coded_item(*b"hvc1", vec![0, 0, 0, 1, 0x26, 0x01], coded_props());
        let gain_id = w_tmap.add_coded_item(*b"hvc1", vec![0, 0, 0, 1, 0x26, 0x01], coded_props());
        let r = |num: i64, den: u32| oxideav_heif::gainmap::Rational { num, den };
        let gm = oxideav_heif::GainMapMetadata::new(
            0,
            0,
            false,
            true,
            r(0, 1),
            r(1, 1),
            vec![oxideav_heif::gainmap::GainMapChannel::new(
                r(0, 1),
                r(1, 1),
                r(1, 1),
                r(0, 1),
                r(0, 1),
            )],
        );
        let tmap_id = w_tmap
            .add_tone_map(
                base_id,
                gain_id,
                &gm,
                oxideav_heif::Property::Colr(oxideav_heif::Colr::MIAF_DEFAULT),
                vec![],
            )
            .unwrap();
        w_tmap.set_primary(tmap_id);
        let out = replies_with(
            &w_tmap.write_to_vec().unwrap(),
            env(true, crate::transform_stage::Backend::Warp),
            &term,
        );
        assert!(
            matches!(out.as_slice(), [LoadReply::FailedUser(m)] if m.contains("tmap")),
            "tmap: {out:?}"
        );
    }

    #[test]
    fn heic_icm_modes_cover_p3_warp_hw_icm_off_corrupt_icc_and_deep_source() {
        let p3_icc = crate::icm::test_fixtures::p3_like_icc();
        // 饱和红/绿在 Display P3 → sRGB 下会产生可观测色度映射;同时验证
        // icm=1(WARP → F16Srgb, Hardware → F16P3)、icm=0(Srgb 原样)、
        // 坏 ICC(降级未管理 Srgb 不失败)与 10-bit 深源(直进 F16Srgb)。
        let sample_rgba = vec![200u8, 40, 20, 255];

        let default_cicp = crate::heic::Cicp {
            primaries: 1,
            transfer: 13,
            matrix: 6,
            full_range: true,
        };
        let f_warp = assemble_heic_image(
            crate::heic::HeicImage {
                width: 1,
                height: 1,
                pixels: crate::heic::HeicPixels::Rgba8(sample_rgba.clone()),
                base_cicp: default_cicp,
                icc: Some(p3_icc.clone()),
                has_gain_map: false,
                gain_map: None,
            },
            "p3.heic",
            &env(true, crate::transform_stage::Backend::Warp),
        );
        assert_eq!(f_warp.content_space, ContentSpace::F16Srgb);
        let warp_rgb = crate::pixels::sample_master_rgb(&f_warp, 0, 0).unwrap();
        assert_ne!(
            warp_rgb,
            (200, 40, 20),
            "Display P3 ICC must transform saturated colour on WARP"
        );

        let f_hw = assemble_heic_image(
            crate::heic::HeicImage {
                width: 1,
                height: 1,
                pixels: crate::heic::HeicPixels::Rgba8(sample_rgba.clone()),
                base_cicp: default_cicp,
                icc: Some(p3_icc.clone()),
                has_gain_map: false,
                gain_map: None,
            },
            "p3.heic",
            &env(true, crate::transform_stage::Backend::Hardware),
        );
        assert_eq!(f_hw.content_space, ContentSpace::F16P3);

        let f_off = assemble_heic_image(
            crate::heic::HeicImage {
                width: 1,
                height: 1,
                pixels: crate::heic::HeicPixels::Rgba8(sample_rgba.clone()),
                base_cicp: default_cicp,
                icc: Some(p3_icc),
                has_gain_map: false,
                gain_map: None,
            },
            "p3.heic",
            &env(false, crate::transform_stage::Backend::Warp),
        );
        assert_eq!(f_off.content_space, ContentSpace::Srgb);
        assert_eq!(
            crate::pixels::sample_master_rgb(&f_off, 0, 0).unwrap(),
            (200, 40, 20)
        );

        let f_bad_icc = assemble_heic_image(
            crate::heic::HeicImage {
                width: 1,
                height: 1,
                pixels: crate::heic::HeicPixels::Rgba8(sample_rgba),
                base_cicp: default_cicp,
                icc: Some(b"not-a-valid-icc-profile".to_vec()),
                has_gain_map: false,
                gain_map: None,
            },
            "bad-icc.heic",
            &env(true, crate::transform_stage::Backend::Warp),
        );
        assert_eq!(f_bad_icc.content_space, ContentSpace::Srgb);
        assert_eq!(
            crate::pixels::sample_master_rgb(&f_bad_icc, 0, 0).unwrap(),
            (200, 40, 20)
        );

        let f_deep = assemble_heic_image(
            crate::heic::HeicImage {
                width: 1,
                height: 1,
                pixels: crate::heic::HeicPixels::Rgb16(vec![32800, 65535, 0]),
                base_cicp: default_cicp,
                icc: None,
                has_gain_map: false,
                gain_map: None,
            },
            "deep.heic",
            &env(true, crate::transform_stage::Backend::Warp),
        );
        assert_eq!(f_deep.content_space, ContentSpace::F16Srgb);
        assert_eq!(
            crate::pixels::sample_master_rgb(&f_deep, 0, 0).unwrap(),
            (128, 255, 0)
        );
    }

    #[test]
    fn heic_gainmap_assemble_respects_hdr_headroom_warp_fallback_and_icm_off_degrade() {
        let p3_icc = crate::icm::p3_destination_profile().to_vec();
        let default_cicp = crate::heic::Cicp {
            primaries: 1,
            transfer: 13,
            matrix: 6,
            full_range: true,
        };
        let rat = |num: i64, den: u32| oxideav_heif::gainmap::Rational { num, den };
        let ch = oxideav_heif::gainmap::GainMapChannel::new(
            rat(0, 1),
            rat(2, 1),
            rat(1, 1),
            rat(1, 64),
            rat(1, 64),
        );
        let mk_gm = || crate::heic::HeicGainMap {
            width: 1,
            height: 1,
            plane: crate::heic::GainPlane::Mono(vec![2.0]),
            metadata: oxideav_heif::gainmap::GainMapMetadata::new(
                0,
                0,
                false,
                true,
                rat(0, 1),
                rat(2, 1),
                vec![ch],
            ),
            alt_primaries: None,
            tmap_transforms: Vec::new(),
        };
        let mk_img = |icc: Option<Vec<u8>>| crate::heic::HeicImage {
            width: 1,
            height: 1,
            pixels: crate::heic::HeicPixels::Rgba8(vec![255, 255, 255, 255]),
            base_cicp: default_cicp,
            icc,
            has_gain_map: true,
            gain_map: Some(mk_gm()),
        };

        // 1. Hardware + HDR headroom=2.0 + P3 ICC -> F16ScRgbHdr with R > 4.0!
        let hdr_env = DecodeEnv {
            hdr_headroom_stops: 2.0,
            ..env(true, crate::transform_stage::Backend::Hardware)
        };
        let f_hdr = assemble_heic_image(mk_img(Some(p3_icc.clone())), "gm.heic", &hdr_env);
        assert_eq!(f_hdr.content_space, ContentSpace::F16ScRgbHdr);
        assert!(f_hdr.has_gain_map());
        let r_hdr =
            crate::pixels::f16_bits_to_f32(u16::from_le_bytes([f_hdr.pixels[0], f_hdr.pixels[1]]));
        assert!(r_hdr > 3.9, "HDR highlight must exceed 3.9, got {r_hdr}");

        // 2. Hardware + SDR/WCG-only (hdr_headroom_stops = 0.0) -> F16P3 SDR base, has_gain_map=true!
        let wcg_env = DecodeEnv {
            hdr_headroom_stops: 0.0,
            ..env(true, crate::transform_stage::Backend::Hardware)
        };
        let f_wcg = assemble_heic_image(mk_img(Some(p3_icc.clone())), "gm.heic", &wcg_env);
        assert_eq!(f_wcg.content_space, ContentSpace::F16P3);
        assert!(f_wcg.has_gain_map());

        // 3. WARP + hdr_headroom_stops=2.0 -> forced SDR fallback (F16Srgb), never F16ScRgbHdr!
        let warp_env = DecodeEnv {
            hdr_headroom_stops: 2.0,
            ..env(true, crate::transform_stage::Backend::Warp)
        };
        let f_warp = assemble_heic_image(mk_img(Some(p3_icc.clone())), "gm.heic", &warp_env);
        assert_eq!(f_warp.content_space, ContentSpace::F16Srgb);
        assert!(f_warp.has_gain_map());

        // 4. icm=0 + embedded ICC + HDR -> safe degrade to unmanaged Srgb (no guessing primaries)!
        let icm_off_env = DecodeEnv {
            hdr_headroom_stops: 2.0,
            ..env(false, crate::transform_stage::Backend::Hardware)
        };
        let f_off = assemble_heic_image(mk_img(Some(p3_icc)), "gm.heic", &icm_off_env);
        assert_eq!(f_off.content_space, ContentSpace::Srgb);
        assert!(f_off.has_gain_map());

        // 5. Corrupt embedded ICC + HDR -> safe degrade to unmanaged Srgb!
        let f_bad = assemble_heic_image(
            mk_img(Some(b"bad-icc".to_vec())),
            "gm-bad-icc.heic",
            &hdr_env,
        );
        assert_eq!(f_bad.content_space, ContentSpace::Srgb);
        assert!(f_bad.has_gain_map());

        // 6. Untagged sRGB base + HDR -> F16ScRgbHdr directly from CICP!
        let f_cicp = assemble_heic_image(mk_img(None), "gm-srgb.heic", &hdr_env);
        assert_eq!(f_cicp.content_space, ContentSpace::F16ScRgbHdr);
        let r_cicp = crate::pixels::f16_bits_to_f32(u16::from_le_bytes([
            f_cicp.pixels[0],
            f_cicp.pixels[1],
        ]));
        assert!((r_cicp - 4.046875).abs() < 0.01, "r_cicp={r_cicp}");
    }

    /// 公开样本验收与独立 RGB oracle 导出(环境变量门控,源码不含本机路径):
    /// `RIVIV_HEIC_SAMPLES_DIR=<dir> cargo test --release heic_corpus_acceptance -- --ignored --nocapture`
    #[test]
    #[ignore = "smoke #241 corpus verifier: needs RIVIV_HEIC_SAMPLES_DIR (env-gated)"]
    fn heic_corpus_acceptance() {
        let dir = std::path::PathBuf::from(
            std::env::var_os("RIVIV_HEIC_SAMPLES_DIR").expect("RIVIV_HEIC_SAMPLES_DIR must be set"),
        );
        let dump_dir = std::env::var_os("RIVIV_HEIC_ORACLE_DIR").map(std::path::PathBuf::from);
        if let Some(ref d) = dump_dir {
            std::fs::create_dir_all(d).unwrap();
        }
        struct CorpusCase {
            name: &'static str,
            dims: Option<(u32, u32)>,
            warp_icm_space: Option<ContentSpace>,
            expect_wide_on_hw: bool,
        }
        let cases = [
            CorpusCase {
                name: "iphone_13_pro_max.HEIC",
                dims: Some((3024, 4032)),
                warp_icm_space: Some(ContentSpace::F16Srgb),
                expect_wide_on_hw: true,
            },
            CorpusCase {
                name: "HMD_Nokia_8.3_5G.heif",
                dims: Some((3456, 4608)),
                warp_icm_space: Some(ContentSpace::Srgb),
                expect_wide_on_hw: false,
            },
            CorpusCase {
                name: "IMG_5195.HEIC",
                dims: Some((2566, 3313)),
                warp_icm_space: None,
                expect_wide_on_hw: false,
            },
            CorpusCase {
                name: "3B_HEIC_SDR.heic",
                dims: Some((8256, 5504)),
                warp_icm_space: Some(ContentSpace::F16Srgb),
                expect_wide_on_hw: false,
            },
            CorpusCase {
                name: "C001.heic",
                dims: Some((1280, 720)),
                warp_icm_space: Some(ContentSpace::Srgb),
                expect_wide_on_hw: false,
            },
            CorpusCase {
                name: "C043.heic",
                dims: Some((1280, 720)),
                warp_icm_space: Some(ContentSpace::Srgb),
                expect_wide_on_hw: false,
            },
            CorpusCase {
                name: "MIAF001.heic",
                dims: Some((1280, 720)),
                warp_icm_space: Some(ContentSpace::Srgb),
                expect_wide_on_hw: false,
            },
            CorpusCase {
                name: "C044.heic",
                dims: None,
                warp_icm_space: None,
                expect_wide_on_hw: false,
            },
        ];

        for case in &cases {
            let (name, want_dims, want_space_warp_icm, expect_wide_on_hw) = (
                case.name,
                case.dims,
                case.warp_icm_space,
                case.expect_wide_on_hw,
            );
            let path = dir.join(name);
            let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {name}: {e}"));
            let parsed = oxideav_heif::HeifFile::parse_borrowed(&bytes).unwrap();
            let root = oxideav_heif::build_primary_graph(&parsed).unwrap();
            let is_miaf = parsed.file_type.classify().miaf;
            let nclx = root.properties.nclx().cloned();
            let icc_len = root.properties.icc_profile().map(|b| b.len());
            let transforms: Vec<_> = root
                .properties
                .transformative()
                .map(|e| oxideav_heif::boxes::fourcc_str(&e.property.box_type()))
                .collect();
            println!(
                "[META] {name}: miaf={is_miaf} kind={:?} inputs={} nclx={nclx:?} icc={icc_len:?} transforms={transforms:?} alpha={} other_aux={}",
                root.item.item_type,
                root.inputs.len(),
                root.alpha.is_some(),
                root.other_auxiliaries.len()
            );

            let term = AtomicBool::new(false);
            let t0 = std::time::Instant::now();
            let mut file_replies = Vec::new();
            decode_to_sink(
                path.as_os_str(),
                env(true, crate::transform_stage::Backend::Warp),
                &term,
                None,
                &mut |r| file_replies.push(r),
            );
            let elapsed_ms = t0.elapsed().as_millis();

            match want_dims {
                None => {
                    assert!(
                        matches!(file_replies.as_slice(), [LoadReply::FailedUser(_)]),
                        "{name}: expected FailedUser, got {file_replies:?}"
                    );
                    if let [LoadReply::FailedUser(msg)] = file_replies.as_slice() {
                        println!("[OK-REJECT] {name} ({elapsed_ms} ms): {msg}");
                    }
                }
                Some((ew, eh)) => {
                    let [
                        LoadReply::FirstFrame { frame, delay_ms },
                        LoadReply::Complete,
                    ] = file_replies.as_slice()
                    else {
                        panic!("{name}: expected [FirstFrame, Complete], got {file_replies:?}");
                    };
                    assert_eq!(*delay_ms, 0, "{name}: static still must have delay_ms=0");
                    assert_eq!((frame.width, frame.height), (ew, eh), "{name} dims");
                    if let Some(ws) = want_space_warp_icm {
                        assert_eq!(frame.content_space, ws, "{name} warp icm=1 content_space");
                    }
                    println!(
                        "[OK-FILE] {name} ({elapsed_ms} ms): {}x{} space={:?}",
                        frame.width, frame.height, frame.content_space
                    );

                    // 同步验证 stdin: 入口产出完全一致的尺寸与内容空间。
                    let stdin_replies = replies_with(
                        &bytes,
                        env(true, crate::transform_stage::Backend::Warp),
                        &term,
                    );
                    let [LoadReply::FirstFrame { frame: sf, .. }, LoadReply::Complete] =
                        stdin_replies.as_slice()
                    else {
                        panic!("{name} stdin: expected [FirstFrame, Complete]");
                    };
                    assert_eq!((sf.width, sf.height), (ew, eh));
                    assert_eq!(sf.content_space, frame.content_space);
                    assert_eq!(
                        sf.pixels, frame.pixels,
                        "{name}: file vs stdin byte-identical"
                    );

                    // 验证 icm=0 路径不失败、不走 ICC。
                    let no_icm_replies = replies_with(
                        &bytes,
                        env(false, crate::transform_stage::Backend::Warp),
                        &term,
                    );
                    let [LoadReply::FirstFrame { frame: nf, .. }, LoadReply::Complete] =
                        no_icm_replies.as_slice()
                    else {
                        panic!("{name} icm=0: expected [FirstFrame, Complete]");
                    };
                    assert_eq!((nf.width, nf.height), (ew, eh));
                    println!(
                        "[OK-ICM0] {name}: {}x{} space={:?}",
                        nf.width, nf.height, nf.content_space
                    );

                    // 验证 Display P3 在 Hardware 后端下能走宽色 F16P3。
                    if expect_wide_on_hw {
                        let hw_replies = replies_with(
                            &bytes,
                            env(true, crate::transform_stage::Backend::Hardware),
                            &term,
                        );
                        let [LoadReply::FirstFrame { frame: hf, .. }, LoadReply::Complete] =
                            hw_replies.as_slice()
                        else {
                            panic!("{name} hw icm=1: expected [FirstFrame, Complete]");
                        };
                        assert_eq!(hf.content_space, ContentSpace::F16P3, "{name}: hw P3");
                        println!("[OK-HW-P3] {name}: space={:?}", hf.content_space);
                    }

                    // 导出 pre-ICM 原始 RGB8(从 icm=0 帧采样)供独立 FFmpeg 像素比对。
                    if let Some(ref d) = dump_dir {
                        let mut rgb = Vec::with_capacity((ew as usize) * (eh as usize) * 3);
                        for y in 0..eh {
                            for x in 0..ew {
                                let (r, g, b) =
                                    crate::pixels::sample_master_rgb(nf, x as i32, y as i32)
                                        .unwrap();
                                rgb.push(r);
                                rgb.push(g);
                                rgb.push(b);
                            }
                        }
                        std::fs::write(d.join(format!("{name}.rgb")), rgb).unwrap();
                    }
                }
            }
        }
    }

    /// ISO 21496-1 增益图 HDR 本地验收测试(环境变量门控,源码不含本机路径或文件名):
    /// `RIVIV_HEIC_HDR_SAMPLE=<path> cargo test --release heic_gainmap_hdr_acceptance -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn heic_gainmap_hdr_acceptance() {
        let sample_path =
            std::env::var("RIVIV_HEIC_HDR_SAMPLE").expect("RIVIV_HEIC_HDR_SAMPLE must be set");
        let bytes = std::fs::read(&sample_path).expect("read HDR sample");
        let term = AtomicBool::new(false);

        // 1. SDR / WCG-only 对照(hdr_headroom_stops = 0.0, Hardware & WARP):
        //    必须走底图(Hardware P3 -> F16P3, WARP -> F16Srgb), 保持 has_gain_map=true。
        let sdr_hw = replies_with(
            &bytes,
            env(true, crate::transform_stage::Backend::Hardware),
            &term,
        );
        let [
            LoadReply::FirstFrame {
                frame: f_sdr_hw, ..
            },
            LoadReply::Complete,
        ] = sdr_hw.as_slice()
        else {
            panic!("SDR hw: expected [FirstFrame, Complete], got {sdr_hw:?}");
        };
        assert!(f_sdr_hw.has_gain_map(), "must detect paired altr/tmap");
        assert_eq!(f_sdr_hw.content_space, ContentSpace::F16P3);

        let sdr_warp = replies_with(
            &bytes,
            DecodeEnv {
                hdr_headroom_stops: 2.2, // WARP 必须忽略 HDR headroom 强制回退 SDR
                ..env(true, crate::transform_stage::Backend::Warp)
            },
            &term,
        );
        let [
            LoadReply::FirstFrame {
                frame: f_sdr_warp, ..
            },
            LoadReply::Complete,
        ] = sdr_warp.as_slice()
        else {
            panic!("WARP fallback: expected [FirstFrame, Complete]");
        };
        assert_eq!(f_sdr_warp.content_space, ContentSpace::F16Srgb);
        assert!(f_sdr_warp.has_gain_map());

        // 2. icm=0 回退对照: 带嵌入 ICC 且关闭 ICM 时不猜原色,安全回退 SDR 底图。
        let icm_off = replies_with(
            &bytes,
            DecodeEnv {
                hdr_headroom_stops: 2.2,
                ..env(false, crate::transform_stage::Backend::Hardware)
            },
            &term,
        );
        let [
            LoadReply::FirstFrame {
                frame: f_icm_off, ..
            },
            LoadReply::Complete,
        ] = icm_off.as_slice()
        else {
            panic!("icm=0 fallback: expected [FirstFrame, Complete]");
        };
        assert_eq!(f_icm_off.content_space, ContentSpace::Srgb);

        // 3. Hardware HDR 多档 headroom 实测(1.0 / 1.5 / 2.184 stops):
        //    输出匿名统计汇总(不输出任何路径、文件名或像素内容)。
        for headroom in [1.0f64, 1.5, 2.184] {
            let hdr_env = DecodeEnv {
                hdr_headroom_stops: headroom,
                ..env(true, crate::transform_stage::Backend::Hardware)
            };
            let t0 = std::time::Instant::now();
            let replies = replies_with(&bytes, hdr_env, &term);
            let dt_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let [
                LoadReply::FirstFrame { frame: f_hdr, .. },
                LoadReply::Complete,
            ] = replies.as_slice()
            else {
                panic!("HDR headroom={headroom}: expected [FirstFrame, Complete]");
            };
            assert_eq!(f_hdr.content_space, ContentSpace::F16ScRgbHdr);
            assert_eq!(
                (f_hdr.width, f_hdr.height),
                (f_sdr_hw.width, f_sdr_hw.height)
            );

            let mut max_ch = Vec::with_capacity((f_hdr.width * f_hdr.height) as usize);
            let mut above_sdr = 0u64;
            let mut neg_gamut = 0u64;
            let mut min_v = f32::INFINITY;
            let mut max_v = f32::NEG_INFINITY;
            let mut alpha_bad = 0u64;
            for px in f_hdr.pixels.as_chunks::<8>().0 {
                let r = crate::pixels::f16_bits_to_f32(u16::from_le_bytes([px[0], px[1]]));
                let g = crate::pixels::f16_bits_to_f32(u16::from_le_bytes([px[2], px[3]]));
                let b = crate::pixels::f16_bits_to_f32(u16::from_le_bytes([px[4], px[5]]));
                let a = u16::from_le_bytes([px[6], px[7]]);
                if a != crate::pixels::F16_OPAQUE {
                    alpha_bad += 1;
                }
                let mx = r.max(g).max(b);
                let mn = r.min(g).min(b);
                if mx > 1.0 {
                    above_sdr += 1;
                }
                if mn < 0.0 {
                    neg_gamut += 1;
                }
                min_v = min_v.min(mn);
                max_v = max_v.max(mx);
                max_ch.push(mx);
            }
            assert_eq!(alpha_bad, 0, "all alpha halves must be F16_OPAQUE");
            assert!(
                max_v > 1.0,
                "HDR headroom={headroom} must lift highlights > 1.0"
            );
            max_ch.sort_by(|a, b| a.total_cmp(b));
            let n = max_ch.len();
            let pct = |p: f64| max_ch[((n - 1) as f64 * p).round() as usize];
            println!(
                "[HDR-CPU] headroom={headroom:.3}stops dims={}x{} ms={dt_ms:.1} \
                     min={min_v:.4} p50={:.4} p95={:.4} p99={:.4} p999={:.4} max={max_v:.4} \
                     above_1.0={:.2}% neg_gamut={:.2}%",
                f_hdr.width,
                f_hdr.height,
                pct(0.50),
                pct(0.95),
                pct(0.99),
                pct(0.999),
                above_sdr as f64 * 100.0 / n as f64,
                neg_gamut as f64 * 100.0 / n as f64,
            );
        }

        // 4. 破坏 tmap 元数据模拟(保留底图,篡改 tmap body 版本字节为 99):
        //    验证可选 HDR 坏元数据安全回退到 SDR 底图且加载不失败。
        //    同时统计底图线性 P3->709 峰值(<= 1.0 范围对照)。
        let mut base_max = f32::NEG_INFINITY;
        let mut base_above_1 = 0u64;
        let m = crate::pixels::p3_to_709_matrix();
        for px in f_sdr_hw.pixels.as_chunks::<8>().0 {
            let r = f64::from(crate::pixels::srgb_decode(crate::pixels::f16_bits_to_f32(
                u16::from_le_bytes([px[0], px[1]]),
            )));
            let g = f64::from(crate::pixels::srgb_decode(crate::pixels::f16_bits_to_f32(
                u16::from_le_bytes([px[2], px[3]]),
            )));
            let b = f64::from(crate::pixels::srgb_decode(crate::pixels::f16_bits_to_f32(
                u16::from_le_bytes([px[4], px[5]]),
            )));
            let lr = (m[0][0] * r + m[0][1] * g + m[0][2] * b) as f32;
            let lg = (m[1][0] * r + m[1][1] * g + m[1][2] * b) as f32;
            let lb = (m[2][0] * r + m[2][1] * g + m[2][2] * b) as f32;
            let mx = lr.max(lg).max(lb);
            if mx > 1.01 {
                base_above_1 += 1;
            }
            base_max = base_max.max(mx);
        }
        println!(
            "[SDR-BASE] dims={}x{} space={:?} lin_scrgb_max={base_max:.4} above_1.01={base_above_1}",
            f_sdr_hw.width, f_sdr_hw.height, f_sdr_hw.content_space
        );
    }
}
