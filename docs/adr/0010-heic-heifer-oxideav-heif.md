# ADR 0010: HEIC/HEIF 手机静图首期路线 = oxideav-heif + heifer-hevc-dec,编解码器类体积破例

- 日期: 2026-12-20
- 状态: 已接受(2026-12-20 用户批准首期接入、后续 ISO 21496-1 增益图 HDR 扩 scope 及含 HDR 最终整库实测体积 +688,640 B / +672.50 KiB;实现票 #241)
- 范围: HEIC/HEIF 手机静图首期输入面(按 #241 开工评论 `7883522410` 选型与范围:独立 `hvc1` 与全 `hvc1` `grid`,含 `irot`/`imir`/`clap`、Display P3 ICC 经既有 ICM、10-bit `F16Srgb`/`F16P3` 深源;经用户后续批准扩 scope 并入与主图 `altr` 配对的 ISO 21496-1 `tmap` 增益图 HDR 线性 scRGB 输出,详见 [ADR 0011](0011-hdr-gainmap-scrgb-output.md));**不含** HEIC 图像序列播放(`msf1`/`.heics`)、独立 `pitm=tmap`、Apple 私有 `auxl` 增益图、`hev1`、`pred` 预测主图,以及留待后续期的 `alpha`、`iden`、`iovl`。
- 上游权威: [s-heic.md](../spikes/s-heic.md)、#241 开工评论 `7883522410` 及前四条技术评审、AGENTS「依赖原则」、[s1-platform-floor](../spikes/s1-platform-floor.md)、[ADR 0001](0001-fail-loud.md)、[ADR 0003](0003-fp16-srgb-master.md)、[ADR 0008](0008-avif-oxideav-size-exception.md)

## 背景

ADR 0008 明文规定「不为任何后续编解码器预设先例——各自 ADR + 拍板」。手机拍照(iPhone / Android)普遍输出 `.heic`/`.heif`,此前在 riviv 处于四层全拒状态。经 #241 四轮评审与实测:

- C/libheif/libde265 违反依赖原则①(外部 C 工具链);Windows WIC HEVC 扩展存在装机漂移与商店依赖,违反原则⑥,永不作唯一路径。
- 顶层 `heifer` crate 内含自研 ICC/序列/AVIF 路径,与既有管线重叠且探针体积约 +879 KiB。
- 复用 `Cargo.lock` 已有、MIT 许可的 `oxideav-heif =0.0.13`(`default-features = false`,纯 standalone 容器层)搭配零依赖纯 Rust HEVC 解码器 `heifer-hevc-dec =1.7.0`,再自建纯 Rust YUV→RGB8/RGB16 核,可避免引入第二套 ISOBMFF 解析器,与 AVIF 臂共享同一容器模型,并在探针与整库中均保持零新 DLL 静态导入。
- 整库 release 体积增量实测为首期纯 SDR **+585,728 B (+572.00 KiB)**、含 ISO 21496-1 增益图 HDR 最终态 **+688,640 B (+672.50 KiB)**,超过依赖原则③单解码格式 ≤ +400 KB 建议线,故立本 ADR 录案并经用户拍板批准。

## 决策

### D1. 依赖与路线(精确锁版 + 升级独立票)

- 直接依赖精确锁版:
  - `oxideav-heif = { version = "=0.0.13", default-features = false }`
  - `heifer-hevc-dec = "=1.7.0"`
- **不引入 `heifer-isobmff` 或顶层 `heifer`**,且 `oxideav-heif` 关闭默认 features(`registry`/`deflate`),保持两 crate 零新增传递依赖、零 `*-sys`/cc/bindgen。
- 依赖原则⑤为**记录性偏离**:`image` 组织生态无纯 Rust HEIC/HEVC 解码器,本实现通过 `src/heic.rs` 与 `src/loader.rs` 接入既有魔数门、预算闸、ICM 与帧管线。
- 风险登记:
  - **HEVC 专利**:`heifer-hevc-dec` README 明示 HEVC 专利许可由使用者自行负责,与免版税 AV1 不同,本 ADR 显式记录。
  - **隐藏接口**:`oxideav-heif::ImageNode` 与 `heifer-hevc-dec::params::Sps` 标 `#[doc(hidden)]`,以精确锁版 + 编译期哨兵测试(`heic::tests::pinned_hidden_api_sentinel_for_oxideav_heif_and_heifer`)保护,任何版本升级一律单开独立票。
  - **单主维护者 bus factor**:两 crate 均为 MIT / MIT-or-Apache-2.0,可独立 fork 冻结。

### D2. 体积破例 = 编解码器类独立锚,不放松依赖原则③

- 探针锚:+578,560 B(正文)/ +553,472 B(双 crate 探针)。
- **#241 整库实测回填(2026-12-20,`rustc 1.98.0`,同 release profile)**:
  - 基线 `28023c7`(v0.9.0):`8,600,064 B`
  - 首期纯 SDR 静图态:`9,185,792 B`(`+585,728 B` / `+572.00 KiB`)
  - 含 ISO 21496-1 增益图 HDR 最终态(零新增 crate,见 [ADR 0011](0011-hdr-gainmap-scrgb-output.md)):`9,288,704 B`(较首期 SDR `+102,912 B` / `+100.50 KiB`,相对基线总计 **`+688,640 B` / `+672.50 KiB`**,约 +8.0%)
- 本破例仅覆盖 #241 的 HEIC/HEVC 解码器及配套增益图 HDR 输出,不放松 400 KB 建议线,也不为未来其他编解码器(如 JXL)预设先例。

### D3. 管线、双轴色彩与首期范围契约

1. **分层嗅探与互斥分流(文件与 `stdin:` 共用)**:
   - 512 B 前缀仅判 `ftyp@0` 候选(现有 `avif::sniff` 优先保留 `avif`/`avis`/`avio` 不变)。
   - 命中 HEIF 候选后按 `MAX_INPUT_BYTES = 128 MiB` 有界读入,沿 `pitm → dimg → ipma` 判定:遇 `av01`/`av1C` 复用已读字节交回 AVIF 臂(B1)。
2. **首期结构与预算/取消**:
   - 仅支持独立 `hvc1` 与叶子全为 `hvc1` 的 `grid`;逐 tile 串行解码并直写目标 RGB 缓冲,每片立即丢弃 HEVC 平面并在 tile 间轮询 `terminate`。
   - 显式传 `DecodeOptions::new().with_max_pixels(1 << 26)`;头信息全 tile 面积之和、实解码累计像素及目标缓冲字节全部受 `1 << 26` px / `MAX_TOTAL_FRAME_BYTES`(512 MiB)双闸约束,解码后复核实际尺寸、位深与覆盖不等式。
   - `clap`/`irot`/`imir` 按 `ipma` 关联序在 RGB 域执行,严禁叠加 EXIF Orientation。
   - 含静态封面的序列容器(如 `C001.heic`)仅显示静态主图、不播放序列;纯序列、`pred`/`rref`、`hev1`、独立 `pitm=tmap`、未实现的 `essential` 属性、以及首期暂缓的 `iden`/`iovl` 均走 ADR 0001 用户级拒绝(保留旧图/空窗口、不弹窗、不退出)。与主图经 `altr` 配对的 ISO 21496-1 `tmap` 增益图由 [ADR 0011](0011-hdr-gainmap-scrgb-output.md) 处理;Apple 私有 `auxl` 增益图归 `other_auxiliaries`,绝不误认成 alpha(`alpha` 留待次期)。
3. **双轴色彩策略与深度语义**:
   - **Axis 1 (YUV→RGB 矩阵/range)**:容器 `colr(nclx)` 最高优先;无 `nclx` 时区分 **MIAF**(ISO/IEC 23000-22:2019/Amd 2:2021 §7.3.6.4 默认 `matrix=6 / Full`,优先于 VUI)与**一般 HEIF**(回退 SPS VUI,无 VUI 落 H.265 默认 `matrix=6 / Limited`)。矩阵仅接受 `{0 identity(仅 4:4:4), 1 BT.709, 5≡6 BT.601}`,集外拒绝。
   - **Axis 2 (RGB→显示 / ICC)**:
     - **有嵌入 ICC**:不过 primaries/transfer 闸。`icm=1` 时交既有 `icm::prepare`(Display P3 ICC 经 WCS 进 `F16Srgb` / Hardware AC `F16P3`);损坏/非 RGB ICC 或 CMM 转换失败遵循 `icm.rs` 既定契约,向 stderr 输出面包屑并降级为未管理 RGB 显示(不令加载失败)。`icm=0` 时跳过 ICC 变换直接显示解码 RGB(与 PNG/JPEG 一致)。
     - **无嵌入 ICC**:校验有效 `(primaries, transfer)` 属于 SDR 接受集(`primaries ∈ {1,2,5,6}` × `transfer ∈ {13,2,1,6}`——纳入 Android/HMD 常见 BT.470BG/SMPTE 170M SDR 编码参数);HDR PQ(16)/HLG(18)/线性(8)/BT.2020(9)/无 ICC Display P3(12) 一律用户级拒绝,不猜色。
   - **深度语义**:8-bit 无非 sRGB ICC 走 BGRA8 `Srgb`,有非 sRGB ICC 经 WCS 进 `F16Srgb`/`F16P3`;10/12-bit 直转 16-bit 满量程 `Rgb16` 进 `assemble_deep_frame` → `F16Srgb`/`F16P3`,绝不经 8-bit 中转。
4. **导航与文件关联**:
   - `.heic` / `.heif` 加入 `playlist::EXTENSIONS`、Ctrl+O 过滤器与 Everything `ext:` 派生前缀;安装器关联表维持上游 9 项不变(同 AVIF 裁定)。

### D4. S1 合规:导入面证据

`dumpbin /imports` 实测(`28023c7` 基线 vs 本票 release 构建):均为 **25 个唯一 DLL**,逐行差集 **零差异(`DLL_DIFF=ZERO`)**,零新增静态 DLL 导入,Win10 1607 平台地板不动。

### D5. 实测性能、峰值内存与独立 RGB 对照

实测摘要见 [s-heic.md §3](../spikes/s-heic.md):
- 8 份公开验收样本全部符合预期(7 份成功 + `C044.heic` 拒绝),文件与 `stdin:` 逐字节一致。
- 独立 RGB 对照(FFmpeg 9.0.1 pre-ICM):iPhone `max=2 / mean=0.6006`,HMD `max=3 / mean=0.9308`,IMG_5195 前 3312 行 `max=2 / mean=0.6111`,3B_SDR 10-bit `max=1 / mean=0.4925`(neighbor),C001 `max=1 / mean=0.0045`,C043/MIAF001 对显式 Full/BT.601 `max=0 / mean=0.0000`。
- 完整 `riviv.exe` 进程峰值内存(WARP, `icm=1`):C001/C043/MIAF001 ~42 MB WS,HMD 16 MP 169.1 MB WS,IMG_5195 314.6 MB WS,iPhone 12 MP Display P3 427.0 MB WS,3B_SDR 45 MP 10-bit 1,442.9 MB WS(1,423.6 MB Commit)。

## 后果

- `riviv.exe` release 体积较 v0.9.0 基线(`8,600,064 B`)共增加 `+688,640 B`(`+672.50 KiB`,含首期纯 SDR `+572.00 KiB` 与 ISO 21496-1 增益图 HDR `+100.50 KiB`),用户已拍板批准按该最终方案合入;发版时统一回填 `AGENTS.md` 体积基线。
- 45 MP 10-bit 静图完整加载(含解码、RGB16、ICM 与 FP16 master)峰值约 1.44 GB,与评审预估一致,后续如有需要可另票优化深源 staging 峰值。
- 次期(`alpha`/`iden`)与末期(`iovl`)继续复用同一 `oxideav-heif` 容器层与 `src/heic.rs` 骨架。
