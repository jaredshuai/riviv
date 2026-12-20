# ADR 0011: HEIC ISO 21496-1 增益图 HDR 线性 FP16 scRGB 直接输出与 SDR 回退

- 日期: 2026-12-20
- 状态为已接受。2026-12-20 用户确认将 ISO 21496-1 增益图 HDR 纳入 #241，并批准 [ADR 0010](0010-heic-heifer-oxideav-heif.md) 记录的体积破例。
- 范围: HEIC 中与当前静态主图通过 `altr` 实体组配对的 ISO 21496-1 `tmap` 派生项(`dimg [primary_id, gain_id]`)之线性光 HDR 重建、Windows FP16 scRGB 真 HDR 呈现(`R16G16B16A16_FLOAT` + `DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709`),以及 SDR / WCG-only / WARP / 异常输入下的SDR 底图回退。**不含** 独立 `pitm=tmap`(非 MIAF 配对)、Apple 私有 `auxl` 增益图、PQ/HLG 裸流解码、暂缓的 `alpha`/`iden`/`iovl`,以及单开票 **#242** 处置的 Windows HDR/ACM 下普通窄色域 sRGB 显示段路径。
- 上游权威: #241 开工评论 `7883522410` 与扩 scope 批复、[ADR 0001](0001-fail-loud.md)、[ADR 0003](0003-fp16-srgb-master.md)、[ADR 0004](0004-ac-aware-wcg-output.md)、[ADR 0006](0006-d2d-effect-chain.md)、[ADR 0010](0010-heic-heifer-oxideav-heif.md)、[s-heic.md](../spikes/s-heic.md)、[s1-platform-floor.md](../spikes/s1-platform-floor.md)

## 背景

ADR 0004(L2)确立了 `OutputSurface::AcScRgb`(`DXGI_FORMAT_R16G16B16A16_FLOAT` + `SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709)`),但在 L2 阶段将信号严格限制在 SDR 参考白 `1.0` 以内,仅扩展色域(WCG),未消费 HDR 高光。

手机 HEIC 实拍照片广泛采用 ISO/IEC 23008-12:2025/Amd 1 + ISO 21496-1 的双图增益图结构:
- `pitm` 为向后兼容的 SDR 底图(如 Display P3 `rICC` 8-bit `grid`),`altr` 实体组将其与 `tmap` 派生项配对,`tmap` 经 `dimg` 依次指向 `[base_id, gain_id]`;
- 增益图多以半分辨率 8-bit 单通道语义编码(常见容器 `nclx 2/2/5/full`、实存 4:2:0),绝不可套用普通 RGB 的 HLG/PQ 解释或误认成 `auxl` alpha;
- 若只换标签或走既有 `F16P3 -> D2D ColorManagement` 链,会在 ICC、master 编码、D2D 效果链或上传阶段被钳位到 `[0, 1]` 或重复套 γ 曲线;同时 Windows ACM 在 SDR 屏幕上(`activeColorMode = 1`,WCG-only)也会把 type 9 `advancedColorEnabled` 置 1,若直接按 `AcState::On` 触发增益图就会把 WCG-only 误判为 HDR。

## 决策

### D1. 区分 HDR、WCG-only 与 SDR 的真实显示器能力探测(零新 DLL)

1. **区分 HDR 与仅 WCG**:
   - 优先调用 `DisplayConfigGetDeviceInfo` type 15(`DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO_2`,wingdi.h 26100,36 B,`activeColorMode` 位于偏移 32 字节):
     - `0` = SDR → `hdr_active = false`
     - `1` = WCG (ACM-SDR,色域扩展但亮度仍为 SDR) → `hdr_active = false`
     - `2` = HDR → `hdr_active = true`
   - 在不支持 type 15 的旧版 Windows 上,按 `IDXGIOutput6::GetDesc1().ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`(或 type 9 `advancedColorEnabled && !wideColorEnforced`)保守回退。
2. **获取真实 OS SDR 参考白与显示器峰值亮度**:
   - SDR 参考白:type 11 `DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL`(`SDRWhiteLevel` 为 80 nit 的千分倍率,合法范围钉死 `1000..=20000`,即 80–1600 nit;`nits = SDRWhiteLevel * 80.0 / 1000.0`,缩放因子 `white_scale = SDRWhiteLevel / 1000.0`);缺失、0 或越界值一律判无效,不进入 HDR。
   - 峰值亮度:通过既有 `GpuStack::dxgi_device` 的 COM 父链(`GetAdapter() -> GetParent::<IDXGIFactory1>() -> EnumAdapters1 -> EnumOutputs -> QI IDXGIOutput6 -> GetDesc1()`)匹配当前窗口所在 `HMONITOR`,读取 `MaxLuminance`(若 ≤ 0 回退 `MaxFullFrameLuminance`);若父 `IDXGIFactory1::IsCurrent()` 变为 `FALSE`(如笔记本屏幕亮度滑块/电源状态/HDR 切换导致动态 `MaxLuminance` 变化),通过 `LoadLibraryW("dxgi.dll")` + `GetProcAddress("CreateDXGIFactory1")` 动态刷新工厂再重枚举,避免读到过时 `DXGI_OUTPUT_DESC1`,**全程不引入 `dxgi.dll` 静态导入**(S1 零新 DLL)。
   - 可用 HDR headroom:`H_target = log2(peak_nits / sdr_white_nits)`(单位 stop,存入 `HdrDisplayCap::headroom_mstops`);当 `!hdr_active`、白位无效、`peak <= sdr_white`、WARP 或 `ac_surface_latched` 时一律归 `0.0` 且 `effective_white_mscale() == 0`。
   - **区分两种白位查询**:`HdrDisplayCap::hdr_white_mscale()` 在 Windows HDR 激活(`hdr_active == true`)且 `sdr_white_mscale ∈ 1000..=20000` 时即返回有效倍率(即使 `headroom_mstops == 0`,例如笔记本降低屏幕亮度后 `MaxLuminance <= SDRWhiteLevel`),供所有 `AcScRgb` 输出臂(`P3ToScRgb` 与 `AcScRgb` 清屏)对齐 OS SDR 参考白;`HdrDisplayCap::effective_white_mscale()` 额外要求 `headroom_mstops > 0`,专供 `ScRgbDirect` 增益图 HDR 呈现。
3. **热感知、瞬态保护与精准重派生**:
   - `display_freshness`(2 s 轮询与 `WM_DISPLAYCHANGE`)、`display_monitor_check`(`WM_MOVE`)及设备重建均比对 `HdrDisplayCap` 变化(含 `sdr_white_mscale` 白位滑块、`peak_nits` 动态变化与 HDR 模式切换),仅当 `(hdr_active, headroom_mstops)` 变化时才触发 `rederive_hdr_masters`(纯 `peak` 在零 headroom 下抖动或纯白位滑块变更仅走 GPU 重绘,不浪费重解码)。
   - `OutputFingerprint` 携带 `hdr_white_mscale`(在 `TransformStage::HdrScRgbDirect` 与 Windows HDR 激活下的 `TransformStage::GpuEffectP3ToScRgb` 上非零,ACM-SDR / Legacy / WARP 均归一为 `0`,不影响既有非 HDR 指纹)。
   - 设备丢失恢复、GPU 重建与表面切换通过 `stack_recovery_rederive_kind` 统一判断。转入 WARP 时重新生成宽色域和 HDR 帧。HDR 解码条件改变或高级颜色表面首次失败时，检查 HDR 帧、缓存和在途请求，即使当前显示的是普通 SDR 或 P3 图。
   - `plan_master_rederive_core` 和 `execute_master_rederive` 清理失效缓存及尚未完成的预载。已激活的预载和在途文件请求按新显示条件重开。无法重新读取的虚拟流若已无法显示，会取消在途请求或清除失效画面，此时需重新提供输入。
   - `display_intent` 通过 `resolve_display_intent_for_hdr` 对高→低(`942.857 -> 211.2`)瞬态竞争做防误锁存保护:若旧 `F16ScRgbHdr` 帧在重解码落地前遭遇一次绘制且 `effective_white_mscale() == 0`,将其折叠为带 `hdr_white_mscale` 的 `DisplayArm::WideBlank`,绝不把 `(ScRgbDirect, 0)` 传给 `build_effect_graph` 而永久误触发 `ac_surface_latched`。

### D2. 结构发现与独立增益平面解码(复用 `oxideav-heif =0.0.13` 元数据解析)

- 通过 `meta.groups_containing(primary_id, b"altr")` 查找与当前主图配对的 `tmap` 项,核验 `meta.derivation_inputs(tmap_id) == [primary_id, gain_id]`;绝不查 `auxl`。
- 复用 `oxideav_heif::gainmap::GainMapMetadata::parse_tmap_body`、`weight`、`channel` 与 `transfer_to_linear`;**不直接调用** `oxideav_heif::gainmap::apply_gain_map`(该内置函数忽略嵌入 ICC、把 4:2:0 单通道增益图按 3 通道 RGB 展开并物化全尺寸 `Vec<f64>` 中间缓冲)。
- 仅当 `hdr_headroom_stops > 0.0` 且 ISO 21496-1 公式 3 权重 `W > 0.0` 时才解码 `gain_id`(支持独立 `hvc1` 与全 `hvc1` `grid`),单通道(`!is_multichannel`)仅读 Y 平面按容器/VUI range 归一化并立刻按公式 1 反归一化为增益图分辨率下的 `GainPlane::Mono(Vec<f32>)`,按增益项自身 `ipma` 顺序执行 `clap`/`irot`/`imir`,受剩余像素工作量预算(`MAX_DECODE_PIXELS - base_decoded_px`)与 tile 间 `terminate` 约束。
- 合法 `altr`/`tmap` 配对即便在 SDR/WCG/WARP 下跳过增益解码,也会在 `PixelFrame` 留下 `has_gain_map = true` 标记,以便后续切换到 HDR 屏幕时自动激活 HDR 重建。

### D3. 线性光合成、防钳位与 `F16ScRgbHdr` 直接呈现通道

1. **底图线性化与色域保留**
   - 带嵌入 ICC 且 `icm=1`:经 `icm::prepare_for_hdr` 校验 RGB v2/v4 并把外域 ICC(如 Display P3 `rICC`)以 `Transform::apply_bgr16`(`BM_16b_RGB` 16-bit)映射到 riviv 内置 Display-P3-D65 容器(sRGB TRC,零 sRGB 色域钳位),再按 H.273 transfer=13 查表线性化。
   - 带嵌入 ICC 但 `icm=0`,或 ICC 损坏/WCS 失败:不猜测原色,安全回退到 SDR 底图并记录 stderr 面包屑。
   - 无 ICC:按已校验的 `base_cicp` 原色与传输曲线查表线性化。
2. **ISO 21496-1 线性光增益应用**:
   - 按 §6.2.2 在 log₂ 域对 `GainPlane` 做像素中心双线性重采样(扫描线即时插值,不分配全尺寸增益图拷贝);
   - 若 `!use_base_colour_space`，只有在 `tmap` 的 `nclx` 明确声明受支持的目标原色时才用 3×3 矩阵转换。原色缺失、未指定或不受支持时，保留 SDR 底图。仅有目标 ICC 时也按此处理。
   - 逐通道执行公式 2 `L_alt = (L_base + k_base) * 2^(W * G) - k_alt`，保留超过 1.0 的高光。在两侧偏移量相等时，`G = 0` 保持原值。
   - 经精确 3×3 矩阵转入线性 BT.709/scRGB(`1.0` = SDR 参考白,`> 1.0` = HDR 高光,`< 0.0` = 超 BT.709 宽色域),编码为有限 IEEE 754 binary16(`[-65504.0, 65504.0]`,Alpha = `0x3C00`),再按 `tmap` 自身 `ipma` 顺序应用 `clap`/`irot`/`imir`。
   - 同步修复 `pixels::f32_to_f16_bits` 对极小值(`< 2^-25`,如线性矩阵相消残差)的移位溢出缺陷,直接刷为带符号零,防止 release 构建下出现异常大值 f16。
3. **新增 `ContentSpace::F16ScRgbHdr` 与 `DisplayArm::ScRgbDirect`(OS SDR 白位标定边界)**:
   - **标度分工(杜绝双重缩放与 80 nit 错标)**:
     - CPU 主缓冲(`ContentSpace::F16ScRgbHdr`)始终保持**相对于用户 SDR 参考白 = 1.0** 的线性 BT.709/scRGB(`> 1.0` 为相对用户 SDR 白的高光,`< 0.0` 为超 BT.709 宽色域),保证 ISO 21496-1 增益语义、状态栏 RGB 读数、GDI 剪贴板复制与 `mip::downscale_box_f16` 均与 OS 亮度滑块解耦。
     - Windows HDR 激活状态下,DWM 将 FP16 scRGB swapchain(`R16G16B16A16_FLOAT` + `DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709`)的绝对 `Y = 1.0` 定义为 **80 nit**,且不会替应用乘 OS SDR 亮度滑块倍率(见微软 Direct3D HDR 文档 *Match your app's reference white to the OS SDR reference white level*)。
     - 因此在 `(Backend::Hardware, any query, AcState::On, F16ScRgbHdr)` 且 `!ac_surface_latched` 且 `stack_face == AcScRgb` 时,`DisplayArm::ScRgbDirect` 走两段纯线性呈现(`PassShape::TwoStage`):
       1. Phase 1 将 `F16ScRgbHdr` 图像与经 `srgb_decode` 线性化的同面背景/白边(白边 = 相对用户 SDR 白 `1.0`)合成到视口尺寸 `R16G16B16A16_FLOAT` 中间表面;
       2. Phase 2 通过单个 `CLSID_D2D1ColorMatrix`(Win8/Win10 1607 原生可用,5×4 对角矩阵 `diag(s, s, s, 1)`、`ALPHA_MODE = PREMULTIPLIED`、`CLAMP_OUTPUT = FALSE`)将线性 RGB 乘当前有效 `s = sdr_white_nits / 80.0` 一次(**Alpha 严格不乘**),直写 `AcScRgb` swapchain 并 `Flush` + `EndDraw`,完全绕过 `CLSID_D2D1ColorManagement` 与 SDR γ 显示效果链(`Sharpen`/`WhiteBalance`/`Contrast`),无二次套曲线与 `[0, 1]` 钳位。
   - **同面 SDR/WCG 一致性修复(`DisplayArm::P3ToScRgb` 与 `AcScRgb` 直接清屏)**:在 Windows HDR 激活(`hdr_active == true`)下,`D2D1ColorManagement(P3 -> D2D1_COLOR_SPACE_SCRGB)` 输出的白点同样是 `1.0 = 80 nit`;若不乘 `sdr_white_nits / 80.0`,不仅普通 Display P3 照片会整张变暗到 `80 / sdr_white_nits`(如 220 nit 下仅 36.4% 亮度),当系统报告 `MaxLuminance <= SDRWhiteLevel`(`headroom = 0`)使增益图安全回退到 P3 底图时,也会整张照片与白边同时发暗。因此当 `hdr_active == true` 且 `hdr_white_mscale > 1000` 时,`P3ToScRgb` 在 `ColorManagement` 之后追加同一个线性 `CLSID_D2D1ColorMatrix(scale, CLAMP_OUTPUT = FALSE, alpha unscaled)`(ACM-SDR `mode == 1` 或 80 nit HDR 时不追加,保持与既有 ADR 0004 一致);`AcScRgb` 的 `direct_pass` 清屏同样按 `hdr_white_mscale` 缩放 RGB,`gpu::resize` 在 `ResizeBuffers` 后防御性重申 `SetColorSpace1(G10_NONE_P709)`。本白位缩放仅作用于 `AcScRgb` 表面,不改动既有 `Legacy` BGRA8、WARP、剪贴板与缓存行为(Windows HDR/ACM 下窄色域 sRGB 的既有 `SrgbToDisplay` 行为由 **#242** 单独处置)。显示条件变化时，旧 HDR 帧暂时使用 `DisplayArm::WideBlank`，文件输入按新条件重新解码。
   - **本地诊断默认关闭**。`RIVIV_HDR_DIAG=1` 输出显示阶段、DXGI、交换链和 Present 的日志。`RIVIV_HDR_DIAG=2` 还会在 `Present(0,0)` 前回读后缓冲并计算亮度分位数，使用时会增加 GPU 同步和读回开销。`RIVIV_HDR_DISABLE=1` 可临时停用增益图，用于同图 SDR 对照。
   - 直接读取缝(状态栏 RGB 与 GDI 剪贴板复制)仅在其 8-bit 读出点对相对 SDR 白的线性 scRGB 做 `[0, 1]` 截断与 sRGB 编码;GPU 渲染与 `mip::downscale_box_f16` 均全程保留 `> 1.0` 高光与 `< 0.0` 宽色域。

### D4. 可选 HDR 降级与安全边界(ADR 0001)

主图可解码时，可选增益图的元数据无效、目标原色不明确、存在不支持的必需属性、解码失败、预算不足或 WCS 失败均回退至 SDR 底图。白位无效、无可用 HDR 余量、嵌入 ICC 但 `icm=0` 时也使用 SDR 底图。收到取消信号 (`terminate`) 时中止加载。

### D5. 实测证据与独立定量色彩审计摘要(2026-12-20,本机 10bpc HDR 单屏,零修改 OS 设置)

> 以下全部亮度与色差数值均为 **GPU 后缓冲软件数字信号值**(Windows FP16 scRGB 定义 `1.0 = 80 nit`,故数字信号 nit ≈ `Y_abs × 80`),**不能代替面板光学测光**。实拍增益图 HEIC 样张仅本机离线只读处理,以下仅留存脱敏匿名汇总统计。

1. **实机正常 `Present(0,0)` 路径 GPU 回读(`renderer=auto`, `RIVIV_HDR_DIAG=2`,零 `-dump-viewport`)**:
   - **实机高亮态(`peak=943 nit`, `sdr_white=220 nit`, `headroom=2.100 stops`, `mscale=2750`)**:匿名 3072×4096 增益图 HEIC 走 `display-stage=hdr_scrgb` / `AcScRgb(fmt=10, scrgb_support=0x3)` / `ScRgbDirect`, `Present(0,0) = S_OK`;中性白背景 `bg_abs=(2.7500, 2.7500, 2.7500, a=1.0000)`(= 220.0 nit), `non_finite=0`, `bad_alpha=0`;`2880×1514` 视口 `absY p50=1.1757 / p95=5.1507 / p99=6.4168 / max=7.8958`(~631.7 nit 信号), `relY p50=0.4275 / p95=1.8730 / p99=2.3334 / max=2.8712`(`Y_rel > 1.0` 占 `16.73%`);`WM_SIZE` 缩至 `1702×864`(`gpu_resize` 重申 `SetColorSpace1`)后 `absY max=7.9300`(~634.4 nit), `relY max=2.8836`(`Y_rel > 1.0` 占 `16.04%`);切图序列(`HDR AcScRgb -> sRGB Legacy C001 -> P3 AcScRgb IMG_5195 -> HDR AcScRgb`)各面状态无泄漏。
   - **实机 SDR 对照与低亮回退**:修前低亮态(`peak=211.2 <= 220`, `headroom=0.000`)因 `P3ToScRgb` 未乘白位倍率导致整图与白边压暗至 80 nit(`absY max=1.0000`,相对 220 nit 仅 36.4%);修后在实机 `RIVIV_HDR_DISABLE=1` 或低亮自动回退(`peak=211.2 <= 220`)下 `P3ToScRgb` 应用 `mscale=2750(2.750x)`,白边 `bg_abs=(2.7500,2.7500,2.7480,a=1.0000)`(= 220 nit),`absY p50=0.5862 / p95=2.1220 / max=2.7499`(`relY p50=0.2132 / max=0.9999`,与 WARP `Legacy` `linY p50=0.2131 / max=1.0000` 一致,`Y_rel > 1.0 = 0.00%`);无增益图 Display P3(`IMG_5195.HEIC`)修后亦对齐 220 nit(`bg_abs=(2.7500,2.7500,2.7480)`, `absY max=2.7479`, `relY max=0.9992`)。WARP 回退(`-renderer warp`)走 `Legacy BGRA8 / F16Srgb / Direct`,零 `AcScRgb`。
2. **模拟峰值 / headroom 的真实硬件 GPU 补测(零修改 OS 设置)**:
   - **同进程真 GPU 热切测试(`hdr_peak_hot_transition_211_943_211_real_gpu`)**:注入 DXGI 峰值 `211.2 -> 942.857 -> 211.2 -> 942.857`,经真实 `GpuStack` + `AcScRgb` + `Present(0,0)`:低态走 `P3ToScRgb(mscale=2750)`(`relY_max=0.9999`, `gt_sdr=0.00%`);低→高重派生为 `F16ScRgbHdr / ScRgbDirect`(`absY max=7.8939`, `relY_max=2.8705`, `gt_sdr=15.43%`);高→低瞬态竞争折叠为 `WideBlank(mscale=2750)` 且 `ac_failure=none`(未误锁存 `ac_surface_latched`);落地 `211.2` 回 `P3ToScRgb`,再恢复 `942.857` 立即回到 `ScRgbDirect`。
   - **独立定量色彩审计匿名汇总(LittleCMS 2 `float64` + 公开解析矩阵 + `libheif` / `FFmpeg` / ISO 21496-1 `float64` 独立参考)**:
     - *标准 Display P3 32 色块与官方 `Webkit-logo-P3.png`(实机 `auto`, `AcScRgb / P3ToScRgb`, `scale=2.750`, 1:1)*:32 色块(含 sRGB 外 P3 红/绿/青/品红/黄)实测 `ΔE00 p50=0.0250 / p95=0.4072 / max=0.6303`(`Δu'v' p95=0.00066`, `rel ΔY p95=0.11%`),sRGB 外负 scRGB 分量完整保留(如 P3 绿 `-0.2246`,P3 红 `-0.0420`),无通道互换与白点漂移;`Webkit-logo-P3.png` 标志与底色对比度实测 `ΔE00=3.061`(LCMS2 参考 `3.047`)。饱和 P3 红残余 `ΔE00 ≈ 0.63` 归因于 D2D `ColorManagement` 对自定义 P3 ICC 负 `rXYZ.Z (-0.00105)` 归零,低于 1.0 JND 阈值。
     - *匿名 12.58 MP 增益图 HEIC 实机 1:1 SDR 底图(测试时实机动态峰值 `211.2 <= 220`, `headroom=0.000`, `auto` 与 `RIVIV_HDR_DISABLE=1` 位一致 `max FP16 diff=0.0`)*:1:1 视口裁剪(`1,706,490 px`)对 `libheif+LCMS2` 实测 `ΔE00 p50=0.0320 / p95=0.2945 / p99=0.5964 / max=1.0525`,剥离 Stage 1 YUV `±1 LSB` 舍入差(`98.47%` 零差、`max=1`)后纯 ICC+GPU 环节 `ΔE00 p50=0.0305 / p99=0.1609 / max=0.2253`,sRGB 外 P3 负分量零钳位。
     - *同图全帧 12.58 MP 真硬件 GPU 1:1 HDR(外部只读 harness 模拟 `peak=942.857 / sdr_white=220 / headroom=2.100 stops`, `W=0.9775`)*:增益平面与独立 `FFmpeg` Y 平面按 `f32` 一致(`max |ΔG|=5.90×10⁻⁸ stops`);纯 GPU `ScRgbDirect` 缩放 vs CPU master `ΔE_ITP p50=0.0271 / max=0.0754`(`non_finite=0`, `bad_alpha=0`);端到端 vs 独立参考全图 `ΔE_ITP p50=0.0527 / p95=0.5727 / p99=1.3769`,其中 **HDR 高光区(`Y_rel > 1.0`, `2,298,704 px / 18.27%`) `ΔE_ITP p50=0.0402 / p95=0.0768 / p99=0.7233 / max=1.8802`**(剥离 YUV 差异后 `max=0.1214`),`Δu'v' p95=0.00007`, `rel ΔY p95=0.075%`,零高光色偏;sRGB 外 P3 负分量区(`110,371 px`, `min=-0.05713` vs 参考 `-0.05730`)零错误钳位。全图单点 `max ΔE_ITP=9.54` 位于 `Y_rel < 0.01` 暗部(占 `>6.0` 仅 `0.010%`),源于 8-bit YUV `±1 LSB` 经增益放大叠加 ST 2084 PQ 近黑陡斜率,剥离 YUV 后全图 `max ΔE_ITP=1.6975`(`>3.0 = 0.000%`)。满权重 `headroom=2.200 (W=1.0)` 同步验证一致。
3. **体积与 PE 导入面**:`target/release/riviv.exe` 最终实测 **`9,288,704 B`**(较 #241 首期纯 SDR `9,185,792 B` `+102,912 B` / `+100.50 KiB`,较 v0.9.0 基线 `8,600,064 B` 总计 **`+688,640 B` / `+672.50 KiB`**,零新增 crate);`dumpbin /imports` 保持 **25 个唯一 DLL**,相对基线 `DLL_DIFF=ZERO`。

## 后果与已知限制

1. **SDR 显示效果链旁路**:`DisplayArm::ScRgbDirect` 刻意绕过 D2D `Sharpen`/`WhiteBalance`/`Contrast` 效果链,以避免 SDR γ 域效果钳位 `> 1.0` 线性 HDR 高光;HDR 域可调效果留待后续单独立项。
2. **缩放滤波边缘振铃**:直接绘制时 `HIGH_QUALITY_CUBIC` 缩放在极高对比度 HDR 边缘会产生轻微负瓣(如实测相对 SDR 白 `min=-0.1496` / 绝对 `-0.4114`),属双三次滤波线性域常见特性,未引入非有限值。
3. **目视反馈与未验证项边界**:
   - *已获实际用户目视反馈*:用户反馈最新版亮度表现正常、并排 A/B 肉眼无明显差异(未记录该次目视当时的 HDR 运行路径)。
   - *仍未验证项*:面板光学分光/色度计实测(上述全为软件数字信号)、物理 OS HDR 开关与多屏热切、以及多通道(`is_multichannel=true`)/10–12 bit 增益图真实样张(当前仅合成单测覆盖)。
4. **未覆盖的 HDR 输入形态与独立议题**:Apple 私有 `auxl` 增益图(非 ISO 21496-1 `tmap`)、裸 PQ/HLG HEIC/AVIF、以及 JPEG UltraHDR 均留待后续分期;独立色彩审计在 Windows HDR 激活且 SDR 配置广色域 ICC 的机器上观察到普通窄色域 sRGB 图像走 `Legacy / SrgbToDisplay` 产生 DWM 合成前输出差异(是否构成重复色彩管理尚待进一步验证),该既有显示段议题已拆出单开票 **#242** 独立处置,不扩大本票范围。
