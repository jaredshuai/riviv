# s-heic — HEIC/HEIF 手机静图首期技术调研与实测证据(#241)

- 对应票:#241(2026-12-20 用户批准首期接入、后续 ISO 21496-1 增益图 HDR 扩 scope 及含 HDR 最终整库实测体积 +672.50 KiB;首期选型与范围以 #241 开工评论 `7883522410` 为准)
- 基线提交:`28023c7`(v0.9.0,`riviv.exe` 8,600,064 B,25 个唯一静态导入 DLL)
- 配套决策:[ADR 0010](../adr/0010-heic-heifer-oxideav-heif.md)(HEIC 首期依赖与体积破例,已接受)、[ADR 0011](../adr/0011-hdr-gainmap-scrgb-output.md)(ISO 21496-1 增益图 HDR scRGB 输出,已接受)

## 1. 候选路线比较

| 路线 | 许可 / 外部工具链 | 容器与解码 | 体积增量(探针/库内) | 结论 |
|---|---|---|---|---|
| C / libheif + libde265 | LGPL + C/CMake 外部工具链 | 全功能 | — | 否决(违反依赖原则①) |
| Windows WIC (HEIF/HEVC 扩展) | 依赖商店付费/装配扩展 | 装机漂移 | — | 否决作唯一路径(违反依赖原则⑥) |
| `heifer` 顶层 crate | MIT/Apache-2.0 纯 Rust | 内置自研 ICC/AVIF/序列 | 探针 +879 KiB | 否决(与既有 WCS ICM/AVIF 重叠且体积翻倍) |
| `heifer-isobmff =1.7.0` + `heifer-hevc-dec =1.7.0` | MIT/Apache-2.0 纯 Rust 零传递依赖 | 需自写 grid/变换/essential/alpha,且引入第二套 ISOBMFF 解析器 | 探针 +553,472 B(原锚 +578,560 B) | 备选,未采纳 |
| **`oxideav-heif =0.0.13`(关默认 feature)+ `heifer-hevc-dec =1.7.0` + 自建 YUV→RGB8/16 核** | **MIT + MIT/Apache-2.0,纯 Rust,零外部工具链,零新传递依赖** | **与 AVIF 臂共用同一套容器解析器(`Cargo.lock` 已有),逐 tile 直写目标 RGB 缓冲** | **整库实测 +585,728 B (+572.00 KiB)** | **首期采纳** |

说明:
- `oxideav-heif =0.0.13` 以 `default-features = false` 直接依赖(关闭 `registry`/`deflate`),`cargo tree -p oxideav-heif -p heifer-hevc-dec` 实测两者均零传递依赖。
- 隐藏接口风险:`oxideav-heif::ImageNode` 与 `heifer-hevc-dec::params::Sps` 均标 `#[doc(hidden)]`,通过精确锁版(`=0.0.13` / `=1.7.0`)、升级独立票与编译期哨兵测试(`heic::tests::pinned_hidden_api_sentinel_for_oxideav_heif_and_heifer`)兜底。
- 专利声明:`heifer-hevc-dec` README 明示 HEVC 专利许可由使用者自行负责(记入 ADR 0010 D1)。

## 2. 评审发现与首期规格约束(B1–B5)

1. **B1 嗅探与互斥**:手机照片的 `hvcC` 常在 512 B 窗口外(iPhone 偏移 2,035、HMD 2,534、`MIAF001.heic` 113,498)。512 B 仅判 `ftyp@0` 候选(保持 `avif`/`avis`/`avio` 先入 AVIF 臂),有界读入(128 MiB 上限)后再沿 `pitm → dimg → ipma` 解析,遇 `av01`/`av1C` 复用已读字节交回 AVIF 臂。
2. **B2 主图范围**:手机拍照普遍为 `grid`(42–63 片 512×512 tile)。首期支持独立 `hvc1` 与全 `hvc1` `grid`,逐 tile 串行解码并直写目标 RGB 缓冲、片间轮询 `terminate`,显式 `max_pixels = 1 << 26` 并对全 tile 头信息与实解码面积做双预算复核。`C001.heic` 仅显示静态主图、不播放序列;纯序列、`hev1`、独立 `pitm=tmap`、`iden`、`iovl` 均用户级拒绝(与主图经 `altr` 配对的 ISO 21496-1 `tmap` 增益图由 [ADR 0011](../adr/0011-hdr-gainmap-scrgb-output.md) 处理;`alpha`/`iden`/`iovl` 留后续期)。
3. **B3 双轴色彩策略**:
   - **Axis 1 (YUV→RGB)**:容器 `nclx` 优先;缺 `nclx` 时区分 **MIAF**(ISO/IEC 23000-22:2019/Amd 2:2021 §7.3.6.4 默认 `matrix=6 / Full`,优先于 VUI)与**一般 HEIF**(回退 SPS VUI,VUI 缺席落 H.265 默认 `matrix=6 / Limited`)。矩阵接受 `{0 identity(仅 4:4:4), 1 BT.709, 5≡6 BT.601}`,集外拒绝。
   - **Axis 2 (RGB→显示)**:有嵌入 ICC 时不过 primaries/transfer 闸,`icm=1` 交既有 `icm::prepare`(Display P3 ICC 走 WCS 进 `F16Srgb`/`F16P3`,坏 ICC 或 CMM 失败按 `icm.rs` 既定语义记 stderr 面包屑并降级未管理显示),`icm=0` 跳过 ICC 直接显示解码 RGB;无 ICC 时仅接受 SDR `primaries ∈ {1,2,5,6}` × `transfer ∈ {13,2,1,6}`,拒绝 HDR PQ(16)/HLG(18)/线性(8)/BT.2020(9)/无 ICC P3(12)。
4. **B4 `pred`/`rref` 与 `essential`**:主图解码路径上存在 `pred` 引用或 `rref`/未实现 `essential` 属性一律用户级拒绝(`C043` 成功,`C044` 拒绝)。
5. **B5 变换与辅助项**:`clap`/`irot`/`imir` 按 `ipma` 关联序在 RGB 域执行,绝不叠加 EXIF Orientation(iPhone 同时带 EXIF 6 与 `irot 3`,仅转一次);Apple HDR gain map 归 `other_auxiliaries`,绝不误认成 alpha。

## 3. 整库实测证据(2026-12-20,本机 `rustc 1.98.0`)

### 3.1 体积与 PE 导入面

- 基线 `28023c7`(v0.9.0):`8,600,064 B`,25 个唯一 DLL。
- #241 首期纯 SDR 静图态(`cargo build --release`,同 `lto = "thin"`, `strip = true`):`9,185,792 B`,增量 `+585,728 B` (`+572.00 KiB`)。
- #241 含 ISO 21496-1 增益图 HDR 最终态(零新增 crate):`9,288,704 B`,较首期 SDR `+102,912 B` (`+100.50 KiB`),相对基线总计 **`+688,640 B` (`+672.50 KiB`)**。
- `dumpbin /imports`:25 个唯一 DLL,相对基线 **零差异(`DLL_DIFF=ZERO`)**,S1 平台地板(Win10 1607)不动(DXGI HDR 输出能力经既有 `IDXGIDevice` COM 父链查询,工厂过期时动态 `LoadLibraryW("dxgi.dll")` 刷新,不引入 `dxgi.dll` 静态导入)。

### 3.2 八份公开验收样本实测(文件入口 + `stdin:` + `smoke241-heic.ps1`)

| 样本 | 实测尺寸 / 方向 | 内容空间(WARP `icm=1` / `icm=0`) | `riviv.exe` 峰值内存(WS / Commit) | 独立 RGB 对照(FFmpeg 9.0.1 pre-ICM) |
|---|---|---|---|---|
| `iphone_13_pro_max.HEIC` | `3024×4032` 竖向单次旋转(48 tile + `irot 3` + 548B Display P3 ICC + 1 gain map 忽略) | `F16Srgb` (`F16P3` on HW) / `Srgb` | `427.0 MB` / `400.0 MB` | `max=2`, `mean=0.6006`, `>2=0.000%` |
| `HMD_Nokia_8.3_5G.heif` | `3456×4608` 竖向单次旋转(63 tile + `irot 3`,一般 HEIF Limited) | `Srgb` / `Srgb` | `169.1 MB` / `147.0 MB` | `max=3`, `mean=0.9308`, `>4=0.000%` |
| `IMG_5195.HEIC` | `2566×3313` 竖向奇数高(42 tile + `irot 3` + 548B ICC) | `F16Srgb` / `Srgb` | `314.6 MB` / `293.2 MB` | 前 3312 行 `max=2`, `mean=0.6111`(FFmpeg 截去第 3313 行) |
| `3B_HEIC_SDR.heic` | `8256×5504` 10-bit 单 `hvc1` 深源(+3144B ICC) | `F16Srgb` / `F16Srgb` | `1442.9 MB` / `1423.6 MB` | `neighbor`: `max=1`, `mean=0.4925`, `>1=0.000%` (`default`: `max=14`, `mean=1.0013`) |
| `C001.heic` | `1280×720` 静态主图(忽略 `msf1`/`moov` 序列) | `Srgb` / `Srgb` | `42.4 MB` / `12.7 MB` | `neighbor`: `max=1`, `mean=0.0045` |
| `C043.heic` | `1280×720` MIAF 独立主图 | `Srgb` / `Srgb` | `41.6 MB` / `11.9 MB` | 对 FFmpeg 显式 `full/bt601/neighbor`: **`max=0`, `mean=0.0000`**(默认 FFmpeg 按 `tv` 解码会截断 `Y>235` 导致 `max=20`) |
| `MIAF001.heic` | `1280×720`(`meta` 位于 113 KB 后) | `Srgb` / `Srgb` | `41.7 MB` / `12.1 MB` | 对 FFmpeg 显式 `full/bt601/neighbor`: **`max=0`, `mean=0.0000`** |
| `C044.heic` | 用户级拒绝(`pred` 参考依赖,rc=0,空画布,零弹窗) | — | — | 预期拒绝 |

### 3.3 ISO 21496-1 增益图 HDR 与独立定量色彩审计摘要

> 完整实测明细见 [ADR 0011 D5](../adr/0011-hdr-gainmap-scrgb-output.md);全部数值为 GPU 后缓冲软件数字信号(非面板光学测光),实拍增益图样张仅作脱敏匿名汇总。

- **实机正常 `Present(0,0)` GPU 回读(`renderer=auto`, `RIVIV_HDR_DIAG=2`)**:实机高亮态(`peak=943 nit / sdr_white=220 nit / headroom=2.100 stops`)匿名 12.58 MP 增益图 HEIC 走 `AcScRgb / ScRgbDirect(mscale=2750)`,白边 `bg_abs=(2.7500,2.7500,2.7500,a=1.0000)`,视口 `relY max=2.8712`(`Y_rel > 1.0` 占 `16.73%`),`Present = S_OK`;低亮态(`peak=211.2 <= 220`, `headroom=0.000`)或 `RIVIV_HDR_DISABLE=1` 安全回退至 `F16P3 / P3ToScRgb(mscale=2750)`(`relY max=0.9999`,无 80 nit 变暗);无增益图 Display P3(`IMG_5195.HEIC`)同步对齐 220 nit;WARP 走 `Legacy BGRA8 / F16Srgb / Direct`。
- **独立定量色彩审计与模拟 headroom 真 GPU 补测(LittleCMS 2 + 解析矩阵 + `libheif`/`FFmpeg`/ISO 21496-1 `f64`)**:
  - *实机标准 Display P3*:32 色块 `ΔE00 p50=0.0250 / p95=0.4072 / max=0.6303`,sRGB 外负 scRGB 分量完整保留;官方 `Webkit-logo-P3.png` 对比度实测 `ΔE00=3.061`(参考 `3.047`)。
  - *匿名 12.58 MP HEIC 实机 1:1 SDR 底图(测试时实机动态峰值 `211.2 <= 220`, `auto` 与 `RIVIV_HDR_DISABLE=1` 位一致)*:vs `libheif+LCMS2` `ΔE00 p50=0.0320 / p99=0.5964 / max=1.0525`,剥离 Stage 1 YUV `±1 LSB`(`98.47%` 零差)后纯 ICC+GPU `max=0.2253`,P3 负分量零钳位。
  - *同图模拟 `headroom=2.100 stops` 全帧 12.58 MP 真硬件 GPU 1:1 HDR(外部只读 harness)及同进程真 GPU 热切测试(`hdr_peak_hot_transition_211_943_211_real_gpu`)*:增益平面 vs FFmpeg Y 平面 `max |ΔG|=5.90×10⁻⁸ stops`;HDR 高光(`Y_rel > 1.0`, `18.27%`)`ΔE_ITP p50=0.0402 / p95=0.0768 / max=1.8802`(剥离 YUV 后 `max=0.1214`),`Δu'v' p95=0.00007`, `rel ΔY p95=0.075%`,纯 GPU 缩放环节 `ΔE_ITP max=0.0754`,P3 负分量零错误钳位。
- **独立议题边界**:Windows HDR/ACM 下普通窄色域 sRGB 图像走 `Legacy / SrgbToDisplay` 仅实测到 DWM 合成前输出差异(是否构成重复色彩管理尚待验证),已单开 **#242** 单独处置,不扩大本票。

## 4. 已验证目视反馈与未验证边界

- **已获实际用户目视反馈**:用户反馈最新版亮度表现正常、并排 A/B 肉眼无明显差异(未记录该次目视当时的 HDR 运行路径)。
- **未验证边界**:
  - 12-bit、4:2:2、4:4:4、单色 HEVC 主图与多通道(`is_multichannel=true`)/高 bit 增益图缺乏公开真实样张,当前由合成单元测试覆盖,端到端真实样本留待后续补充。
  - `alpha`(C052)、`iden`、`iovl` 与 Apple 私有 `auxl` 增益图明确划出本期,留待后续实现与验收。
  - 面板光学测光、物理 OS HDR 开关与多屏热切未纳入自动验收(上述量化数据均为软件数字信号)。

## 5. 人工桌面 QA 清单(#241 验收参考)

1. **启动与显示**:运行 `target\release\riviv.exe <公开 HEIC 样本>`(含竖向 `irot`、10-bit 及含增益图 HEIC)→ 窗口正常启动,方向仅旋转一次不倒置,标题与尺寸显示正确;HDR 屏且 `peak > sdr_white` 下增益图高光正常呈现、低亮或 SDR 屏下与 SDR 底图白点一致不变暗。
2. **拖放换图**:向已打开窗口拖入另一张 `.heic`/`.heif` 及普通 `.png`/`.jpg` → 正常切换显示,窗口尺寸不变,从 HDR/P3 图切到普通图无亮度或表面状态残留。
3. **Ctrl+O 打开**:按 `Ctrl+O` 弹出文件对话框 → 默认图片过滤器可见 `.heic`/`.heif` 文件,选中后正常加载显示。
4. **坏图 / 不支持项拒绝**:打开 `C044.heic` 或截断坏 `.heic` → 不弹错误框、窗口不退出、保留旧图(空窗时保持空画布),遵循 ADR 0001 用户级拒绝。
5. **关闭窗口**:按 `Esc`/关闭按钮/`Alt+F4` 关闭窗口 → 进程干净退出(退出码 0),无残留后台进程或崩溃。
