<!-- lazypack:start block=artifacts-register src=DECISIONS.md@0.3.0 gen=bfce1f5fd317b6a0 input=a4942594f8f48dc9 fp=3c27e06bf86347b5 -->
# 产物登记册 (ARTIFACTS)

> 派生自 lazypack-discipline 固定层 DECISIONS.md@0.3.0（依据 lazypack-setup 内置快照编译，来源内容标识: 1c78a216d27b82666c9724701f858f2bafe2b10d；离线事实源查阅 lazypack-setup/references/DECISIONS.md）§4。
> 原则：一个东西只有一个家；能推导出来的不手写；有生命周期的写清何时死。

## 1. 产物状态词与流转规则

| 状态词 | 含义 | 流转约束 |
|---|---|---|
| `current` | 当前唯一的现行有效基准 | **在同一主题/用途的权威范围内全局唯一**（不同 feature 规格或多项有效 ADR 可各自主管对应主题的 current）。经明确确认存在替代关系的新产物标为 `current` 时，被替代旧产物方可标记为 `superseded` 并互指；未确认替代关系的不自动假定废弃 |
| `reference` | 外部素材、外部规范、参考设计 | 永久作为参照依据 |
| `exploration` | 探索方案、对比调研 | 仅供比对，不作为实现基准 |
| `superseded` | 已废弃或被取代的旧产物 | 状态变化本身不构成文件移动或删除授权；按材料类型、保留目的、有效引用及四步关卡（确认替代、核查引用、安全封存、登记更新）处理；setup 首期保持原位保留（preserve-existing），不执行自动 `git mv` 物理迁移；登记行同步更新互指新产物 |
| `pipeline` | 由源文件生成的派生品（图标、数据） | 登记源与生成器命令；严禁手工修改派生文件，重新运行 pipeline 生成 |
| `wip` | 正在编写或设计中的未决草案 | 完成后裁决为 `current` 或归档 |

> [!IMPORTANT]
> **未登记产物视为未决**：册上查不到的产物，先向维护者核实，严禁按文件名或创建日期猜测新旧！

## 2. 现存产物登记表

| 产物相对路径 | 类别 | 状态 | 来源/对应票/ADR | 说明 |
|---|---|---|---|---|
| docs/agents/issue-tracker.md | 任务跟踪 | current | 外部前置(Matt 约定) | GitHub Issues + gh CLI 约定;前置双检通过(有实质正文) |
| RELEASE.md | 发版规范 | current | lazypack 固定层 §5 | 块内固定发版纪律;块外=项目层打包与版本方案(SemVer/首发 v0.1.0,2026-09-23 裁定) |
| docs/agents/roles.md | 角色映射 | current | lazypack 固定层 §3 | 六角色防撞车边界+Skill 映射+留存策略 ideas-pool |
<!-- lazypack:end block=artifacts-register -->

## 3. 项目自选材料与存量文档登记（非受管协作区）

> 本区由团队与 Agent 协同维护，位于受管托管区外部。遵循保留既有模式（preserve-existing），登记已存在各逻辑区域的实际原件、探索性想法池、访谈纪要归档或外部参考素材。八大逻辑区域（方向、需求与验收、设计与决策、规则与术语、工作与进度、现状与使用说明、验证与观察、来源材料）为逻辑导航，不强制预建八个物理目录。支持 path#anchor 细粒度定位；setup 重跑保持本区已有手工排版与字节不变：

| 产物相对路径 / 锚点 | 逻辑区域 | 状态 | 维护者 / 更新触发 | 来源 / 替代关系 / 依据说明 |
|---|---|---|---|---|
<!-- 示例：| README.md#快速开始 | 现状与使用说明 | current | 维护者与各角色 / 上手流程或命令变化时 | 根目录快速上手指引 | -->
<!-- 示例：| specs/pay-v2.md | 需求与验收 | current | 规划者 / 支付网关变更时 | 现行支付网关重构规格；supersedes specs/pay-v1.md | -->
<!-- 示例：| specs/pay-v1.md | 需求与验收 | superseded | 规划者 / 历史保留 | 初版支付规格；superseded by specs/pay-v2.md；原位保留 | -->
<!-- 示例：| docs/ideas/inbox.md | 来源材料 | exploration | 团队与规划者 / 讨论产生新想法时 | 规划研讨碎片想法池，非现行基准 | -->
| docs/overview.md | 现状与使用说明 | current | 书记员/架构变化时 | 项目总览与「给图→上屏」流程(#111 起) |
| docs/adr/0001-fail-loud.md | 设计与决策 | current | 规划者/错误处理策略变化时 | ADR:系统级失败显式直报 |
| docs/adr/0002-d2d-wcs-render-stack.md | 设计与决策 | current | 规划者/渲染栈变化时 | ADR:D2D/WCS 渲染栈(M6 基石) |
| docs/adr/0003-fp16-srgb-master.md | 设计与决策 | current | 规划者/精度链变化时 | ADR:L1 FP16 gamma-sRGB master(#137 探针钉) |
| docs/adr/0004-ac-aware-wcg-output.md | 设计与决策 | current | 规划者/输出级变化时 | ADR:L2 AC 感知宽色域输出(#151/#157;D4 两态实证 2026-09-29) |
| docs/adr/0005-svg-resvg-full.md | 设计与决策 | current | 规划者/SVG 依赖复议时 | ADR:resvg-full 体积破例(#152;D6 交互式重栅) |
| docs/adr/0006-d2d-effect-chain.md | 设计与决策 | current | 规划者/效果链扩展或 WARP 排除解除复议时 | ADR:D2D 显示效果链地基(#182 裁定 O1-O6;实现票族 #183①起) |
| docs/adr/0007-winhttp-update-check.md | 设计与决策 | current | 规划者/更新机制扩展(O1 下载安装/O2 启动检查后继刀)时 | ADR:应用内更新检查 notify-only(#210;WinHTTP 静态导入,双臂 dumpbin 证据) |
| docs/adr/0008-avif-oxideav-size-exception.md | 设计与决策 | current | 规划者/AVIF 依赖复议时 | ADR:AVIF 输入面 oxideav 体积破例(#220;2026-10-26 补登——原漏登,#235 spike 登记时发现) |
| docs/adr/0009-trusted-download-install.md | 设计与决策 | current | 规划者/更新信任锚或密钥仪式复议时 | ADR:下载+验签+安装信任锚(#237;ed25519-compact 域分离+双形态安装+riviv-sign;#235 spike 裁决落案) |
| docs/adr/0010-heic-heifer-oxideav-heif.md | 设计与决策 | current | 规划者/HEIC 依赖或分期范围复议时 | ADR(已接受):HEIC 手机静图首期 oxideav-heif+heifer-hevc-dec 路线与编解码器类体积破例(#241;首期按开工评论 7883522410,含 HDR 最终实测 +672.50 KiB / 零新 DLL,2026-12-20 用户批准) |
| docs/adr/0011-hdr-gainmap-scrgb-output.md | 设计与决策 | current | 规划者/HDR 输出或增益图范围复议时 | ADR(已接受):HEIC ISO 21496-1 增益图线性光重建与 Windows FP16 scRGB 真 HDR 输出及 SDR 回退(#241 扩 scope,较首期 SDR +100.50 KiB / 零新 crate 与 DLL,2026-12-20 用户批准) |
| smoke/ | 验证与观察 | current | 执行者/冒烟脚本增改时 | GUI 冒烟脚本 16 份(含 smoke241-heic.ps1 #241、smoke173 故障注入矩阵 #172)+golden81/golden90 语料+README;QA 机器面主力 |
| docs/spikes/s-fault-injection.md | 验证与观察 | current | 调查者/故障注入手段复议时 | 注入手段选型证据链:合成弦被忽略/TDR 框弃/PnP-VM 需提权→seam 定案(#172) |
| docs/spikes/s1-platform-floor.md | 验证与观察 | current | 调查者/平台地板再评估时 | min-OS 钉死 1607 的导入表证据(#97) |
| docs/spikes/s-svg.md | 验证与观察 | current | 调查者/SVG 复议时 | SVG=resvg-full 体积推迟结论(#97) |
| docs/spikes/s-avif.md | 验证与观察 | current | 调查者/#138 触发器评估时 | AVIF 三路线输入面结论(#97;#136 解绑后=移出 M8 的 L3 观察票 #138) |
| docs/spikes/s-d2d-effects.md | 验证与观察 | current | 调查者/effect chain 咨询复议时 | D2D 显示效果链开题证据:挂点/API/语义/表面 + 开放问题 O1-O6(#180) |
| docs/spikes/s-playlist-pane.md | 验证与观察 | current | 调查者/playlist pane 咨询复议时 | playlist pane 开题证据:上游零规格/复用缝/侵入面/热键余量 + 开放问题 O1-O6(#197) |
| docs/spikes/s-i18n.md | 验证与观察 | current | 调查者/I18N 咨询复议时 | I18N beyond en/zh-CN 开题证据:上游双表机制/复用缝/测试缝/安装器面/翻译供给 + 开放问题 O1-O6(#201) |
| docs/spikes/s-auto-update.md | 验证与观察 | current | 调查者/更新面咨询复议时 | 应用内更新检查开题证据:横评(框架 vs 原生 Win32)/PE 导入基线/GitHub API 渠道/WinHTTP+ADR 硬前置 + 开放问题 O1-O6(#208) |
| docs/spikes/s-startup-update-check.md | 验证与观察 | current | 调查者/启动检查复议时 | 启动自动检查开题证据(#214;落地 #217/#218;2026-10-24 补登——原漏登,s-v6-chrome 登记时发现) |
| docs/spikes/s-v6-chrome.md | 验证与观察 | current | 调查者/v6 主题化复议时 | Common-Controls v6 chrome 开题证据:manifest-only 激活/零新 DLL/视觉矩阵 13 面(四 Dialog 实测+Rename 未测)/度量漂移 1 项/合成探针阴性观察(#227;O1 拍板待用户) |
| docs/spikes/s-trusted-download.md | 验证与观察 | current | 调查者/O1 下载安装后继刀复议时 | 下载+安装信任锚开题证据:CNG 双证据否决/纯 Rust 横评带数字/下载通道+端到端仪式实测/RELEASE 仪式与 portable 自替换推演 + 拍板项 P1-P4(#235) |
| docs/spikes/s-heic.md | 验证与观察 | current | 调查者/HEIC 后续分期或依赖复议时 | HEIC 手机静图首期调研与整库实测证据:容器/解码选型、B1-B5 约束、8 样本/FFmpeg RGB 对照/峰值内存/首期 SDR +572.00 KiB 与含 HDR 总计 +672.50 KiB / dumpbin 零新 DLL / 匿名色彩审计摘要与人工 QA 清单(#241) |
| docs/agents/triage-labels.md | 规则与术语 | current | 规划者/标签词汇变化时 | 五标签分诊词汇 |
| docs/agents/domain.md | 规则与术语 | current | 规划者/文档架构变化时 | 单上下文+ADR 约定 |
| docs/plan-26-association-nsis.md | 需求与验收 | reference | 书记员/历史留档 | #26 安装族历史规格;特性已交付,原位保留 |
| docs/ideas/inbox.md | 来源材料 | exploration | 规划者/新想法产生时 | 碎片想法池(非现行基准) |
| CHANGELOG.md | 工作与进度 | pipeline | 书记员/每次发版 | git 提交历史经 git-cliff 编译(cliff.toml 为策略);严禁手工修改派生文件;再生成命令见 RELEASE.md 项目层 |
