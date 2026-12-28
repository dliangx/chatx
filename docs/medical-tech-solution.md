# ChatX 医学诊断智能体——整体技术方案（V1）

> 定位：本文档回答"**怎么建**"——框架选型、模块边界、端到端流程、小程序（X）与 Rust 主应用的集成边界、实现难点。产品方向、路线图、法规与门禁（G1–G8）以 [`medical-ai-plan.md`](medical-ai-plan.md)（中文 [`medical-ai-plan-cn.md`](medical-ai-plan-cn.md)）为准；本文中 §x.y 交叉引用均指该计划文档，Phase 0–3 / M0–M5 沿用其编号。
>
> 状态：设计草案 V1（2026-12-28）。基于代码库实际状态：Slint 1.18 GUI、wasmer/WAMR 双 WASM 后端、vendored llama.cpp `525dba565`、libp2p P2P、GPL-3.0-only、edition 2024。

---

## 1. 总体判断（三条技术主线）

1. **重计算离线、轻计算在线**。体素级分割、3D 配准、模型拟合、变异打分全部在离线 Python 管线（`scripts/`）完成，产出**签名 artifact**（TOML/SQLite/JSON + manifest）；应用内只做三类计算：确定性算术（Rust 工具）、LLM 推理（llama.cpp）、呈现（Slint/WASM canvas）。这条线贯穿所有 Phase——它同时是性能策略、法规策略（避免端上医疗器械计算）与产品策略（应用面保持精简）。
2. **信任边界 = 进程/沙箱边界**。Rust 核心（crypto、权限、审计、推理、存储）是信任根；X 小程序是**不可信呈现/扩展层**，经 wasmer（桌面/Android）或 WAMR（iOS）沙箱运行，能力只能经 `x_` import ABI 获得，默认拒绝 fs/net。医疗小程序永不直接触达 SQLite、权重或网络。
3. **叠加而非 fork**。医疗能力 = 现有模型无关框架（Tool trait、注册表、三态权限、审计、压缩、语音、视觉）之上的**档案（profile）+ 工具集 overlay**；`crates/agent` 核心零改动或微改动。新代码位置遵守既有依赖方向（D1/D2）：框架在 `crates/agent`，"触碰系统"的能力实现在 `apps/cli`，接线与 UI 在 `apps/chat`。

---

## 2. 框架与技术选型总览

| 层 | 选型 | 状态 | 理由 / 备注 |
|---|---|---|---|
| GUI | **Slint 1.18**（`apps/chat`） | ✅ 已有 | 声明式、跨平台、已在用；医疗视图 = 新增 `.slint` 文件（报告视图、问诊 UI、轨迹图）；不引入 Web 技术栈 |
| LLM 推理 | **vendored llama.cpp**（`525dba565`，patch 进 workspace）+ GGUF + mtmd | ✅ 已有 | GEMMA4 arch、GEMMA4V/GEMMA4A 投影层已验证；Metal/Vulkan/CPU；`[patch.crates-io]` 保证单一 ggml 副本 |
| 工具协议 | **Track B（prompt-based）**：系统提示清单 + 解析器；Track A（原生 chat template + GBNF）为可靠性升级路径 | ✅ 已有（D5） | 医疗工具集扩展先走 Track B；语法约束在 MedGemma 2 上验证后升级 |
| 异步/并发 | **tokio** + actor 线程（`ai.rs` 的 `Cmd::Send → agent_loop` 模式） | ✅ 已有 | 推理在阻塞线程池，UI 经 channel 流式接收（`ToolEvent::Output` 已支持工具流式输出） |
| 存储 | **SQLite（sqlx）** | ✅ 已有 + 迁移 | 新表 `states/nodes/edges/evidence/reports`（migration）；图查询 `WITH RECURSIVE` CTE；静态加密见 §6-10 |
| P2P / E2E | **libp2p** + `signaling`（chatx-signal/chatx-stun）；ed25519 设备身份 | ✅ 已有 | 家庭群 = 天然级联筛查通道（计划 §11.3）；报告签名复用设备身份 |
| 小程序宿主 | **crates/wasmhost**：wasmer（Cranelift，桌面/Android）+ WAMR（iOS，解释器 + wamrc AOT 后备），同一 `x_` ABI | 🟡 P0 冒烟 | `policy.rs`（manifest/权限/内存限额/ed25519 签名校验）已规划；`x/x-m` 为骨架（列表/上传/签名验证/分发） |
| 小程序 SDK | **x/appsdk**（Rust bindings + 文本光栅化原语） | 🟡 仅 4 个 import | 现有 `x_log/x_now_ms/x_frame_commit/x_input_poll`；扩展提案见 §5.3 |
| 3D | **Blender**（blender-mcp + headless 脚本；GPL-3.0，与主程序许可兼容） | MCP 配置（可选） | 3D 默认引擎（sculta 为 CAD 内核，已全面移除）：`execute_blender_code` 结构化控制 + `blender --background --python` 复杂场景；渲染 PNG 经 "images" 契约回传；离线医学 3D 管线（mask→网格、MPR/CPR）同样走 Blender Python API |
| 语音 | **Silero VAD → Qwen3-ASR（Candle/GGUF）→ TTS（matcha-zh-en / Kokoro int8，sherpa-onnx）** | ✅ 已有 | 医疗口述 = 复用语音环；E4B GEMMA4A 原生音频输入为未来路径（§6-14） |
| PDF | crates/pdf（+ 规划中 pdfview 小程序） | ✅/🟡 | 报告导出 PDF；pdfview 属 X 五个内建小程序规划 |
| 移动端 | `apps/platform`（Kotlin/Swift 壳）+ **crates/bridge**（稳定 C-ABI，无依赖） | ✅ 已有 | bridge 是无 tokio/slint 的 C-ABI 面——医疗移动端能力经此暴露，不破坏壳层 |
| 离线 ML 管线 | **Python**：PyTorch、nnU-Net 衍生/TotalSegmentator 级分割、SimpleITK/Elastix 配准、scikit-learn/贝叶斯（DHSSM 拟合）、ESM/AlphaMissense（变异打分） | ❌ 新建（`scripts/`） | 全部离线；产出签名 artifact；环境用 uv/lockfile 固定可复现（§8） |
| 分发 | 主程序 GPL-3.0-only；小程序经 x-m 签名分发；**不捆绑模型权重**（HAI-DEF 运行时下载） | 既有约束 | GPL 与 HAI-DEF/小程序分发的法律审查见 §6-13 |

**选型纪律**：不新增数据库（无 Neo4j/向量库——MKG 用 SQLite CTE，向量检索留待后续经 SQLite 扩展评估）；不引入 Web 前端；不为医疗 fork agent 核心。任何新依赖须过 §6-13 的许可审查。

---

## 3. 代码布局与依赖方向（新代码落点）

```
crates/
├── agent/            # 现有，零改动核心（Tool trait、注册表、agent_loop、llama 后端）
├── mkg/              # 新建（叶子 crate）：nodes/edges/evidence 存储 + CTE 链查询 + 抽取管线钩子
├── dhssm/            # 新建（叶子 crate）：状态模式、时间序列存储、确定性动力学、θ 估计、轨迹
├── core/             # 现有：config（目录元数据 + 按模型医疗预算提示）、crypto、storage
├── sqlite/           # 现有：+ states/nodes/edges/evidence/reports 表（migration）
├── wasmhost/         # 现有（P0 冒烟）：+ 新 x_ imports（§5.3）+ 医疗类小程序权限策略
├── voice/            # 现有：STT/TTS/VAD（医疗口述复用）
├── bridge/           # 现有 C-ABI：移动端医疗能力出口（不新增抽象）
apps/
├── cli/src/capabilities/
│   ├── medical/      # 新建：mkg_query、mkg_explain、drug_recommend、dhssm_track、
│   │                 #   dhssm_predict、clinical_calc、report_extract、inquiry_next、
│   │                 #   red_flag_scan、carrier_risk、vasc_measure（全部 impl Tool trait）
│   └── permissions.rs # 现有：医疗工具策略（默认 ask 姿态）
├── chat/
│   ├── ai.rs         # 档案组合："medical" 档案加载诊断工具集 + 问诊流
│   ├── medical.rs    # 新建：报告组装、ed25519 签名、红旗检测、部署模式门禁
│   └── ui/           # 新建 .slint：报告视图、轨迹图、问诊 UI
scripts/              # 新建（Python 离线管线，全部产出签名 artifact）：
├── build_mkg.py      # Phase 1：开放来源 → SQLite 种子
├── fit_dhssm.py      # Phase 1+：动力学拟合 → 参数 TOML
├── variant_effects.py # Phase 1+：ESM/AlphaMissense → evidence 行
├── register_3d.py     # Phase 2：ITK/Elastix 离线配准
├── segment_vessels.py # Phase 2+：CTA 血管/器官分割 + 形态测量
└── dicom_convert.py   # Phase 1b/2：DICOM → 管线友好格式（窗宽窗位、门控标签保留）
x/
├── appsdk/           # 扩展：x_ai_query、x_store_kv、x_notify（§5.3，append-only ABI）
└── apps/             # 新建医疗小程序：轨迹可视化（Phase 2）、急救指南/用药清单/计算器（A9，待 X 成熟）
```

依赖方向保持无环（与 D1–D6 一致）：

```
crates/agent ← apps/cli ← apps/chat        （框架 ← 能力实现 ← 接线/UI）
crates/{mkg,dhssm} ← apps/cli capabilities （叶子 crate，被医疗工具实现依赖）
crates/wasmhost ← apps/chat（小程序容器）；x/appsdk 只依赖 ABI，不依赖主 workspace
```

关键纪律：`crates/agent` 的 `Tool` trait、注册表、agent_loop、llama 后端**不因医疗而改动**——医疗工具集是 registry 的普通注册项，自动获得清单注入、权限、审计、截断、错误反馈自校正。`mkg`/`dhssm` 作为叶子 crate 不反向依赖 apps。

---

## 4. 端到端流程

每条流程标注：负责模块、权限/审计挂点。所有流程共享同一信任根（Rust 核心）；小程序只出现在 F6。

### F1 文本问诊（主流程，Phase 0 即全量可用）

```
用户输入（Slint 聊天页 / 语音 F3 / @bot）
  → red_flag_scan（确定性关键词/正则层，置于模型之前，计划 §3.6）
  → 命中红旗 → 急救响应流程（F7'，§计划 10.4）【强制，不经模型自觉】
  → 未命中 → agent_loop：medical 档案系统提示（工具清单注入）
      ├─ inquiry_next / mkg_query（MedGemma 2 工具调用循环，GBNF/prompt 协议）
      ├─ 结构化问诊流：临床路径模板（WHO/NICE 风格，MKG 数据）驱动下一问
      └─ PHR 三清单（问题/用药/过敏）读写（SQLite，§计划 10.1）
  → 鉴别诊断：对照 MKG 版本化诊断标准（§计划 10.5）+ drug_recommend（DDI/肾调整经 clinical_calc，Rust 确定性）
  → dhssm_track / dhssm_predict（第 1 层确定性动力学 → 风险轨迹 + 发病窗口 + 驱动路径）
  → medical.rs 组装 report 对象（计划 §3.5）→ red_flags/disclaimers 结构化字段
  → ed25519 签名（设备身份）+ 时间戳 + audit_log_ref → 审计日志（强制，不可关）
  → Slint 渲染（气泡 + Typst 公式）/ PDF 导出
```

权限挂点：每个医疗工具经三态策略（`tool-policies.toml`，默认 ask 姿态）；审计覆盖每次工具调用与报告签名。

### F2 图像/切片阅片（2D，Stage A，Phase 1）

```
附件（照片或 CT/MR 切片导出图）
  → 模型驱动视觉开关（D3：MedGemma-2-26B + mmproj → ON；无 mmproj → 隐藏附件 UI）
  → mtmd 帧输入（MtmdBitmap → GEMMA4V 投影层）
  → 系统性阅片提示（测试用例 H 模式：lines/tubes/lungs/heart/bones）
  → report_extract：结构化发现 + MKG 解剖区域标签（肺叶→段→亚段，part_of 层级）
  → 并入 F1 的 report 对象；置信度 + "需复核"为结构化字段
```

边界：**不做 3D 配准**（Stage A 定义）；DICOM 原生摄取走 `dicom_convert.py` 离线转换（§6-5），Phase 1 先支持导出图/截图路径。

### F3 语音口述（复用现有语音环）

```
麦克风 → Silero VAD → Qwen3-ASR（文本）→ 进入 F1（医疗档案系统提示 + 工具集）
  → 响应文本 → 句级流式 TTS（matcha-zh-en / Kokoro）
```

医疗增量：ASR 中文医疗术语微调评估（M3）；E4B GEMMA4A 原生音频输入为未来替代路径（未验证，§6-14）。医生口述→结构化病历（计划 A7）复用同一条环。

### F4 DICOM/CTA 血管分析（Phase 2+，V-B 离线管线）

```
DICOM（医院导出/设备）
  → dicom_convert.py：解析（元数据、窗宽窗位、ECG 门控标签）→ 管线友好格式；
    非门控/自由呼吸采集在此被结构性标记（计划 §3.7 决策 2）
  → segment_vessels.py（离线 GPU）：TotalSegmentator 级/nnU-Net 衍生分割
    → 血管 mask/中心线、MPR/CPR/MIP 重建切片、定量表（狭窄 %、HU 斑块定性、
      Agatston、动脉瘤径线）——全部作为签名 artifact 落盘
  → 应用消费 artifact（只读）：vasc_measure（Rust）做展示层算术复核；
    Blender（离线渲染）病灶情境；影像变量写入 DHSSM states 时间序列（计划 §3.7 决策 3）
  → 报告：每个数字携带管线版本 + evidence 行 + "需放射科医生复核"标记
```

铁律：**app 内永不分割**（计划 §3.7）；G8（数据许可 + NMPA 三类路径）解决前，V-C 声明类功能不发布。

### F5 3D 配准（Phase 2，Stage B 离线）

```
患者影像 + 开放解剖模型（3D Slicer 样本/Visible Human 衍生，G6 许可核查）
  → register_3d.py（ITK/Elastix，离线）→ 每患者解剖坐标 artifact
  → TRE 验证（landmark，G-B 门禁：临床可接受 mm 内才进 Stage C 应用内渲染）
  → 失败回退：仅 2D 声明（计划 §12.4 G-B）
```

### F6 小程序流程（X 运行时）

```
用户打开小程序（聊天附件/入口）
  → x-m 列表 → 下载/校验（ed25519 manifest 签名，policy.rs）→ wasmhost 实例化
    （wasmer Cranelift：桌面/Android；WAMR：iOS，吞吐不足时 wamrc AOT 预编译后备）
  → 按需加载、关闭即销毁（X README 设计）
  → 小程序经 x_ imports 取能力（§5.3）：
      x_frame_commit → 宿主合成显示；x_input_poll → 输入
      x_ai_query（提案）→ 宿主工具分发（三态权限门禁，流式回传）
      x_store_kv（提案）→ 作用域隔离的存储；x_notify（提案）→ 提醒调度
  → 医疗类小程序策略：默认 deny fs/net；AI 调用逐工具过权限
```

### F7 家庭级联（E2E 通道，ChatX 独特能力）

```
家庭群（libp2p P2P + E2E 加密）内一名成员确诊遗传病
  → 级联筛查邀请（opt-in）→ 各成员设备本地风险评估（carrier_risk 孟德尔算术，零幻觉）
  → 结果只留在家庭 E2E 通道；监护访问（§计划 9.3）管未成年/长者记录
```

### F7' 急救响应（红旗命中后）

tel: 拨打急救、位置共享（X SDK geo）、旁观者 CPR 节奏指导（语音环/TTS）——计划 §10.4；检测→响应工作流闭环，"只检测不响应是死路"。

### 异步证据整合（横切）

真实照护带外到达（今天症状、3 天化验、下周影像）→ "新证据到达 → 重估 → 通知用户"（notify-rust 桌面通知）——计划 §10.1；当前 F1 假设同步会话，此为 Phase 1 结构性补课项。

---

## 5. 小程序（X）vs Rust 集成边界

### 5.1 四条边界原则

1. **信任原则**：密码学、权限、审计、推理、存储、医疗定量计算 → **永远 Rust**（信任根）。小程序是不可信沙箱代码，永不直接触达 SQLite/权重/网络。
2. **计算归属原则**：医疗定量计算（狭窄 %、孟德尔算术、CrCl、DDI、Lung-RADS 尺寸）→ **永远 Rust 工具**（可审计、金标准测试、零幻觉、语法约束）；小程序只做呈现与交互。计算器类小程序的"算术"也必须经宿主工具或极简纯算术 + 宿主复核。
3. **更新节奏原则**：呈现/交互迭代快 → 小程序（x-m 签名分发，热更新，不动主程序版本）；算法/知识/ABI → Rust + 离线管线（随 app 版本发布，经审计）。
4. **降级保障原则**：小程序运行时不可用（旧设备、iOS 解释器吞吐不足、WASM 未启用）时，Slint 原生 UI 必须有完整回退——主流程（F1–F3）永不依赖小程序存活。

### 5.2 决策矩阵

| 能力 | 落点 | 理由 |
|---|---|---|
| LLM 推理、约束解码、流式输出 | Rust（crates/agent） | 信任根；WASM 沙箱不应触达权重/KV |
| 工具注册表、三态权限、审计 | Rust（agent + capabilities） | D2 既定；审计不可关 |
| MKG/DHSSM 存储与查询 | Rust（crates/mkg、dhssm + sqlite） | 静态加密、migration、CTE 查询在服务端侧 |
| 医疗定量计算（11 个工具） | Rust（apps/cli/capabilities/medical/） | 原则 2：可审计、可金标准测试 |
| 红旗检测 | Rust（模型之前的确定性层） | 绝不依赖模型自觉 |
| 报告组装、ed25519 签名 | Rust（apps/chat/medical.rs + core） | 设备身份签名基础设施已存在 |
| 语音环（VAD/ASR/TTS） | Rust（crates/voice） | 实时音频流；Candle/sherpa-onnx 原生 |
| 模型下载/目录 | Rust（models.rs） | 断点续传、hf-mirror 白名单 |
| 问诊 UI、聊天主流程 | **Slint 原生** | 原则 4：主流程降级保障 |
| 报告视图、轨迹图 | Slint 原生（Phase 0–1）→ 小程序增强（Phase 2） | 先保可用，再谈扩展 |
| 轨迹可视化小程序 | X（canvas） | 计划 §6 Phase 2 既定；3D 视图用 Blender 离线渲染帧 |
| 急救指南/用药清单/计算器 | X（A9，待 X 运行时成熟） | 呈现层快迭代；计算经宿主工具（原则 2） |
| 3D 解剖渲染 | Blender（MCP/headless，默认）→ 渲染帧进 X canvas/Slint | CAD 内核不适用医学体数据；Blender 一套工具链覆盖建模+渲染+离线管线（GPL-3.0 兼容） |
| PDF 查看 | pdfview 小程序（X 五内建规划） | 已有文档查看器家族 |
| DICOM/CTA 重计算 | **离线 Python 管线**（既非小程序也非 app 内） | 主线 1：重计算离线 |
| 家庭级联流程 | Rust E2E 通道 + X 问诊 UI（未来） | 数据主权：结果不出家庭通道 |

### 5.3 `x_` import ABI 扩展提案（append-only）

现有 4 个：`x_log`、`x_now_ms`、`x_frame_commit`、`x_input_poll`。X README 已规划 canvas/input/fs/net/geo/dialog。医疗新增提案：

| import | 语义 | 管控 |
|---|---|---|
| `x_ai_query` | 请求宿主工具分发（工具名 + JSON args → 响应/流式块） | 逐工具过三态权限；医疗类小程序默认仅白名单工具（mkg_query、clinical_calc、vasc_measure 只读算术） |
| `x_store_kv` | 作用域隔离键值存储（per-app_id，经 sqlite 加密面） | 原则 1：不落明文；小程序间隔离 |
| `x_notify` | 提醒调度（随访/用药 → notify-rust） | 配额；用户可见的提醒清单 |
| `x_geo` | 位置（急救位置共享） | 已有规划；医疗用途仅 F7' |

ABI 纪律：只增不改不删（append-only）；manifest 声明所需 import 集，`policy.rs` 按类管控（医疗类默认 deny fs/net）；iOS WAMR 解释器吞吐不足时 wamrc AOT 预编译（X README §1.1 既定机制）。

---

## 6. 实现难点与对策

按"难点 → 影响 → 对策 → 阶段"列出。与计划文档 §8/§12 的风险条目对应但不重复其法规/机构内容，这里只谈**工程技术**。

1. **工具协议可靠性（Track B 解析器）**——prompt-based 协议下模型可能产出非法 JSON/残缺 tool fence；医疗工具参数含嵌套 schema。对策：解析器容错 + 错误反馈自校正（agent_loop 已有）；MedGemma 2 上验证 Track A（原生 chat template + GBNF）后升级；测试用例 C 类（协议合规）作回归门禁。Phase 0。
2. **KV 预算 vs 128K 上下文**——`kv_budget_mb=2048` 对长 EHR/状态历史太小；医疗纵向记录 + 工具清单注入挤压上下文。对策：按模型元数据化预算（config 增加 per-model 提示）；上下文压缩策略对医疗档案的保留规则（问题/用药/过敏清单优先于闲聊）。Phase 0–1。
3. **采样参数硬编码**——temp=0.8 对医疗推理偏高（发散风险）。对策：per-model 元数据（M2）；医疗档案默认低温度，评估集验证。Phase 1。
4. **量化档位 vs 医疗 token**——Q4 对医疗术语损伤更大（社区发现 + 1.5 q4_0 过拟合前科）。对策：M3 评估决定目录默认档；Q6/Q8 档提供；关键场景高精度。Phase 1b。
5. **DICOM 摄取**——真实影像是 DICOM（元数据、窗宽窗位、SR、门控标签）；当前设计假设照片附件。对策：Phase 1b 先走 `dicom_convert.py`（pydicom 离线转换，保留门控标签 → 结构性标记非门控采集）；评估纯 Rust 解析器（生态成熟度存疑，§8）作 Stage 2 路径；这是 V-B 的硬依赖（计划 §9.4）。Phase 1b–2。
6. **3D 配准六难**——模态鸿沟、动态解剖、患者间变异、无金标准、误差传播、算力（计划 §12.2 全文）。对策：离线 ITK/Elastix + TRE 门禁（G-B）+ 失败回退 2D；应用内配准（Stage C）仅在门禁通过后。Phase 2。
7. **血管分割模型与数据**——TotalSegmentator 级/nnU-Net 衍生模型的许可与微调数据（G8）；心脏运动伪影 → 假性狭窄。对策：公开 CTA/MICCAI 数据先行证伪方法；非门控采集结构性标记；定量声明停留在"测量、需复核"直到 V-C 门禁。Phase 2+。
8. **"离线/在线"边界纪律**——最大工程诱惑是把分割/配准塞进 app（WASM？端上推理？）。对策：架构铁律（主线 1）+ CI 检查 `scripts/` 产物签名；任何"端上重计算"提案须过 §6-13 法规审查。持续。
9. **WASM 沙箱能力暴露面**——`x_ai_query` 是小程序触达 LLM/工具的唯一通道，暴露不当即绕过权限/审计。对策：逐工具过三态权限（复用 `tool-policies.toml`）；医疗类小程序默认 deny fs/net + 工具白名单；manifest import 集声明 + `policy.rs` 强制；内存限额。Phase 1（X 成熟后）。
10. **SQLite 静态明文**——已验证 `text_content` 可 sqlite3 直读；患者状态/报告不能如此。对策：扩展密封密钥库模式（per-profile 数据密钥）；这是 Phase 0 阻塞项（计划 §9.3）。Phase 0。
11. **多患者隔离与监护**——家庭设备多份健康记录；谁可查看谁需策略模型。对策：profile 级数据密钥 + 角色化访问（监护、未成年）；与 §5.2 存储决策绑定。Phase 0–1。
12. **Slint 医疗视图**——报告对象渲染（推理链、证据链、轨迹图）非 Slint 现成组件。对策：新 `.slint` 视图 + Typst 公式；轨迹图先 Slint 原生（降级保障），X canvas 版后置；3D 视图用 Blender 离线渲染帧（已决：Blender 默认，sculta 移除）。Phase 0–2。
13. **GPL-3.0 与分发组合**——主程序 GPL-3.0-only；小程序是独立 artifact 经 x-m 分发；模型权重 HAI-DEF 不捆绑；医院分发签名报告需法律审查（计划 §9.2）。对策：GPL 对小程序/离线管线产物的传染边界做法律意见；EULA 透传 HAI-DEF §3.2（G4）。Phase 0。
14. **E4B 音频（GEMMA4A）平台验证**——Metal/Vulkan 上未验证。对策：Phase 1 spike（计划 §8-6）；不达标则语音环路径（F3）即终态。Phase 1。
15. **26B MoE 延迟**——消费级硬件交互问诊的 tokens/s 目标未定。对策：Phase 0 实测延迟预算（计划 §9.6）；流式 UX（已有）；MoE A4B 激活量是优势但内存池 ~20GB 是门槛；移动端 E4B 降级路径（计划 §9.5 离线能力矩阵）。Phase 0。
16. **知识投毒/提示注入**——文献摄取是敌意文本面。对策：人工审核队列 = 显式安全边界 + 隔离区（计划 §9.3）；抽取关系入库前 quarantine；MKG 边权重不自动升级。Phase 1。

---

## 7. 里程碑 → 技术交付映射

| 里程碑 | 技术交付（代码级） | 验证 |
|---|---|---|
| **M0 ✓** | MedGemma-2-26B 目录条目（config.toml + models.rs） | 已交付 |
| **M1 = Phase 0** | `crates/mkg`、`crates/dhssm`（L1）、`apps/cli/capabilities/medical/`（11 工具中的 6 个：mkg_query、drug_recommend、dhssm_track、clinical_calc、red_flag_scan、report_extract）、`apps/chat/medical.rs` + 医疗档案、sqlite migration（states/nodes/edges/evidence/reports + 静态加密）、红旗语料、签名报告 v1、审计 | 有界场景端到端（F1）；MedQA 子集 + 红旗召回 |
| **M2 = Phase 1a** | `fit_dhssm.py`（DHSSM L2）、照护计划引擎 v1、`variant_effects.py`、PGx/家系/carrier_risk、MKG 抽取管线 + 审核队列、评估集、采样参数元数据、@bot 医疗工具集接线 | DHSSM 留出验证；MKG 审核增速；PGx 规则金标准测试 |
| **M3 = Phase 1b** | Stage A 2D 定位（F2 + DICOM 转换路径）、语音口述、量化档位评估、移动端 E4B、`x_ai_query` import（若 X 就绪） | G-A 门禁（vs 放射科阅片）；延迟预算实测 |
| **M4 = Phase 2** | `register_3d.py`、`segment_vessels.py`（V-B）、Blender 3D 渲染管线、轨迹可视化小程序、PK/PD popPK 拟合、部署模式门禁执行 | G-B（TRE）、G-C（popPK）、G-D（盲态阅片） |
| **M5 = Phase 3** | V-C（法规门禁内）、获批场景上线、知识库更新节奏、设备群模型更新、家庭级联流程（F7） | G-E（法规就绪）；上市后监测钩子 |

---

## 8. 开放问题（需决策/验证）

1. **DICOM 解析器**：纯 Rust 生态（dicom-rs 类 crate）成熟度未验证——Phase 1b 前做 spike，决定"离线 pydicom 转换"是否长期路径。
2. **体数据 artifact 格式**：masks/体数据用 NIfTI？RRB？自定义 + SQLite 索引？——影响 `segment_vessels.py` 输出与应用消费接口，Phase 2 前定。
3. **3D 渲染路线**：已决（2026-12-28）——**Blender 默认**，sculta（CAD 内核）全面移除；Blender 经 blender-mcp/headless 脚本做建模、体渲染（MPR/CPR）与网格重建，渲染帧进 X canvas/Slint；app 内不做实时 3D 视口（重计算离线主线）。遗留：Blender 移动端不可用 → 移动 3D 走离线 artifact 查看。
4. **Python 管线环境**：uv + lockfile？容器化（Docker）？可复现性 = 注册档案要求。
5. **x-m 医疗小程序分发合规**：区域市场（中国）的小程序分发渠道与备案要求——与 G5 法规路径联动。
6. **E4B 移动端可行性**：内存/电池降级矩阵未设计（计划 §9.5）。
7. **向量检索**：MKG 文献 RAG 是否需要 SQLite 向量扩展（sqlite-vec 类）——Phase 1 抽取管线规模决定。
8. **多模型路由**：医疗→MedGemma、日常→Qwen3 的真路由留待 Phase 1 后评估（计划 §4）；技术方案暂按"一次一个活动 LLM"。

---

## 附：与计划文档的引用约定

- 本文 §x.y 交叉引用（如 §3.7、§10.7、§12.4）指 [`medical-ai-plan.md`](medical-ai-plan.md) / [`medical-ai-plan-cn.md`](medical-ai-plan-cn.md) 的章节；本文自身章节以"本文 §"或上下文区分。
- 门禁编号（G1–G8、G-A–G-E）、Phase 0–3、M0–M5、工具名、表名与计划文档完全一致；**两文档同步更新**（见记忆约定 medical-plan-bilingual-sync 的同一纪律：改计划即查本文是否需要镜像修改）。
