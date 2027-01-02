# EasyAI 文档索引

本文件是 `docs/` 目录的入口，用于索引和记录目录下的说明文档。新增、重命名或删除文档时，
请同步更新本表。

## 文档列表

| 文档 | 主题 | 状态 | 主要内容 |
|---|---|---|---|
| [design.md](design.md) | 产品与架构总体设计 | draft for review | 问题与目标、核心概念（Recipe / Probe / Resolver / Job / Lifecycle）、数据模型、模块划分、UI、安全与测试策略。适合先读，建立整体认识。 |
| [install-methods.md](install-methods.md) | Git 仓库安装方式研究 | research / recommendation | 归纳 release 资产、安装脚本、系统/语言包管理器、VCS、容器、便携包、源码构建等安装渠道，给出发现信号、评分模型、Recipe schema 建议、生命周期影响与跨平台生命周期/启动发现说明。 |
| [tiers-and-platform-detection.md](tiers-and-platform-detection.md) | 安装档位与平台判定 | implementation reference | 从用户安装/维护成本定义 T0–T4、各档识别信号、目标渠道映射、OS/架构 token 规则、平台矩阵，以及当前代码的映射状态。修改导入/安装方式判定时必读。 |
| [import-fetch-install-method-analysis.md](import-fetch-install-method-analysis.md) | Import application Fetch 安装方式分析 | implementation reference | 记录点击 Fetch 后从 GitHub Release 资产与 README 命令（npx、包管理器、Docker、Dockerfile、Compose 等）生成安装方式，再按本机条件和 T0–T4 设置筛选排序的完整实现链路。 |
| [preflight-requirements.md](preflight-requirements.md) | 安装前环境检测 | proposal（未实现） | 提出把运行环境条件数据化，在预览、计划、安装三个阶段检查依赖、版本、权限等前置条件，并给出补救方式。 |
| [usage-guidance-strategy.md](usage-guidance-strategy.md) | 应用使用指引策略 | proposal for review | 定义 USE 模型、按安装方式绑定 usage、证据来源与运行时验证、覆盖度指标和 LLM 使用边界。 |
| [import-warning-actions.md](import-warning-actions.md) | 导入警告的可操作化 | proposal（仅设计） | 将导入 GitHub 仓库时的只读警告改为「问题 + 可执行动作」，包括数据模型、各类警告的处理方式与落地步骤。 |
| [harness-options.md](harness-options.md) | Harness 方案对比 | options analysis | 对比确定性执行器、只读诊断、受限 Agent 三种 harness 的自动化程度、风险、适用任务与推荐实施顺序。 |
| [smoke-harness.md](smoke-harness.md) | Smoke Harness 架构设计 | implementation reference | 制作期与运行期边界、harness+CI 系统位置图、生命周期驱动/残留断言/失败注入/双产物模式等功能架构，以及引擎 EventSink 改造、容器编排、三层 CI、推断回归语料、包管理元数据转换器、LLM recipe 生成管线与签名 catalog 的技术架构（Phase 1–4 已实现）。 |
| [catalog-repo.md](catalog-repo.md) | 独立签名社区 Catalog 仓库 | implementation reference | 社区 catalog 仓库布局、PR 贡献流程与 CI 冒烟闸门、Ed25519 签名索引格式、pinned 公钥与客户端离线缓存同步。 |
| [logging-improvements.md](logging-improvements.md) | 日志改进清单 | checklist（已完成） | 记录应用日志、任务日志、命令输出与错误上报等改进项及完成状态。 |

## 按场景查阅

- 了解产品全貌：从 `design.md` 开始。
- 修改安装方式、档位或平台识别：阅读 `install-methods.md` 与 `tiers-and-platform-detection.md`。
- 排查 Import application 点击 Fetch 后的安装方式分析：阅读 `import-fetch-install-method-analysis.md`。
- 设计安装前检查或依赖处理：阅读 `preflight-requirements.md`。
- 设计安装后的使用指引：阅读 `usage-guidance-strategy.md`。
- 改进导入体验或错误提示：阅读 `import-warning-actions.md`。
- 评估自动化/Agent 能力边界：阅读 `harness-options.md`。
- 设计或实现 recipe 冒烟验证与 CI：阅读 `smoke-harness.md`。
- 排查日志与任务记录：阅读 `logging-improvements.md`。

## 维护约定

- 文档状态使用以下取值：`draft for review`、`proposal（未实现）`、`research / recommendation`、`implementation reference`、`options analysis`、`checklist（已完成）`。
- 新增文档时，在本文件「文档列表」中补充一行，并在「按场景查阅」中按需添加入口。
- 文档中的实现细节应与代码保持一致；若仅讨论方案，请在文档开头明确标注状态。
