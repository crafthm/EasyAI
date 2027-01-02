# Smoke Harness 架构设计（制作期 Recipe 验证）

状态：proposal（未实现）
关联：[design.md](design.md) §3.1 / §9、[harness-options.md](harness-options.md)（术语区分）、`todo/ROADMAP.md` Phase 1

## 1. 术语与定位

本项目中 "harness" 已有既定含义：[harness-options.md](harness-options.md) 定义的是**运行期执行/诊断 harness**（Option A 确定性执行器 / B 只读诊断 / C 受限 Agent）。

本文档的 **smoke harness（冒烟 harness）** 是另一个东西：**制作期的 recipe 验证驱动器**。它在一次性容器环境中驱动 Option A 的同一套引擎操作，把"这个 recipe 能否兑现产品承诺"从人工判断变成机器可执行的断言。

- 使用者：CI、引擎开发者、catalog 贡献者。**最终用户永不接触。**
- 用户得到的是它的产物：经过验证的 recipe（签名 catalog），以及安装时仍保留的运行期检查。
- 必要性：单元测试证明"引擎逻辑自洽"（mock 世界）；产品承诺是关于真实副作用的（装得上、起得来、停得掉、卸得干净、数据保留），只能真实执行验证。没有它，recipe 的批量生产（推断/元数据转换/LLM/社区 PR）只是批量生产未经验证的 JSON。

## 2. 制作期与运行期边界

| 维度 | 制作期（authoring time） | 运行期（runtime） |
|---|---|---|
| 场所 | 仓库 / CI / 贡献者机器 | 用户机器 |
| 参与者 | 开发者、CI、社区贡献者 | 最终用户 |
| 活动 | recipe 生产（规则推断、包管理元数据转换、LLM 生成、社区 PR）+ 验证闸门 | 安装/启动/停止/卸载/更新/配置 |
| 输入 | README、release 元数据、上游包管理清单 | 已验证的 recipe + 本机 probe |
| 输出 | 签名 catalog 中的 recipe（数据） | 机器状态变化 + 日志 |
| 确定性要求 | 允许不确定性（LLM/推断），但必须过闸门 | 严格确定性，离线可复现 |
| LLM | 仅在此处生成候选 recipe（schema 约束） | 永不参与安装路径（D5/D7/D10） |
| 时间性 | 应用发布后持续运转（recipe 是数据，独立分发） | 随应用版本发布 |

**不变量：**

1. smoke harness 只替换**调用者**（UI+人 → 自动驱动器）与**环境**（用户机器 → 一次性容器），绝不复制引擎逻辑；调用的是 `commands.rs` 包装的同一批引擎函数。
2. 制作期的一切不确定性（LLM、推断改进、批量验证）被闸门过滤后，才以**数据**（recipe）形式到达运行期。
3. 运行期不掺入测试/生成逻辑；harness、CI、LLM 生成管线不出现在用户机器上。
4. 冒烟通过 ≠ 全平台保证。报告记录实际验证范围（镜像 × 方法），UI 如实标注；GPU/GUI/异构平台由 manual lab 与运行期检查补位。

**与运行期检查互补而非替代：** harness 证明"recipe 在干净环境是对的"；运行期的 health check、`usage_check`、卸载预览证明"这台真实机器上实际装好了"。两者都保留。

## 3. harness + CI 系统位置图

```
            制作期（仓库 / CI / 贡献者机器）                     运行期（用户机器）

  recipe 来源: 规则推断 / 元数据转换 / LLM 生成 / 社区 PR          React UI
        │                                                          │ invoke
        ▼                                                          ▼
   schema lint                                              commands.rs（Tauri 适配层）
        │                                                          │
        ▼                                                          │
  ┌─ CI ────────────────────────────────┐                          │
  │ L1 快速门禁：单测 / lint / 编译检查   │                          │
  │ L2 冒烟门禁：pinned 模式（PR 触发）   │                          │
  │ L3 nightly 巡检：live 模式（漂移）    │                          │
  └──────────────┬──────────────────────┘                          │
                 ▼                                                 │
          smoke harness                                            │
     （宿主编排器 + 容器内驱动器）                                   │
                 │                                                 │
                 │ 驱动同一批引擎函数 ─────────────────────────────►│
                 ▼                                                 ▼
        一次性容器 × N                                  engine: resolve / methods /
                 │                                     lifecycle / jobs / update
                 │ 全部断言通过                                  │
                 ▼                                                 ▼
          签名 catalog ──── 已验证 recipe ──────────►   OS / 包管理器 / docker
                                                       + 运行期检查: health /
                                                         usage_check / 卸载预览
```

架构位置一句话：**smoke harness 是与 `commands.rs` 平级的第二个引擎客户端**；CI 不在运行期架构内，是制作期设施；harness 是把运行期引擎放进制作期循环执行的桥。

## 4. 功能架构

| # | 功能 | 说明 |
|---|---|---|
| F1 | 生命周期驱动 | 对任意 recipe × method 执行 `install → start → health → stop → uninstall`，零 per-app 代码 |
| F2 | 后置断言 + 残留扫描 | 每阶段断言 + 安装前后环境快照 diff（见下表） |
| F3 | 失败注入 | 断网、下载中取消、health 超时、非零退出 → 断言回滚/失败语义干净 |
| F4 | 双产物模式 | pinned（录制 fixture，确定性，PR 门禁）/ live（最新上游，nightly 漂移探测） |
| F5 | fixture 录制 | 录制 GitHub API 响应与 release 资产；与推断回归语料库（ROADMAP Phase 2）共用 |
| F6 | 矩阵与隔离 | recipe × 基础镜像 × 模式；每格独立容器、超时与资源上限；单格失败不阻塞其他报告 |
| F7 | 报告与漂移检测 | 结构化 result.json + 汇总表；nightly 与上次结果 diff，失败 → 隔离 recipe 版本 + issue |

**F2 断言矩阵：**

| 阶段 | 断言 |
|---|---|
| install 后 | installed record 存在；版本为真实版本（非 URL/`portable`）；产物/可执行文件存在 |
| start 后 | 进程存活或 supervisor 状态正确；`health_url` 通过（无 health 的应用按 "Not monitored" 语义断言进程） |
| stop 后 | 进程消失；端口释放 |
| uninstall 后 | `app_dir` 删除；包管理器记录清除（deb/rpm/brew/npm…）；容器/镜像/卷按策略清理；`keep_paths` 数据仍在 |
| 全程 | 残留扫描：`app_dir` 之外的文件系统 diff、包数据库 diff、docker 资源 diff，对照 recipe 声明的边界 |
| 失败注入 | 失败后 staging 目录（`.staging-*`，见 `methods.rs`）清理；卸载部分失败时 installed record 保留并标 failed（U-04 语义） |

## 5. 技术架构

### 5.1 引擎前置改造（ROADMAP Phase 1.1）

实测耦合度（2027-01-01）：`methods.rs`(4027 行)/`resolve.rs`/`probe.rs`/`db.rs`/`usage.rs` **零 Tauri 引用**；耦合仅在事件发射——`jobs.rs`、`lifecycle.rs`（install/start/stop/uninstall/refresh_states 5 个函数）、`update.rs`（check_all/emit）；`catalog.rs` 已是 `Option<&AppHandle>`。改造成本低：

1. **抽出 lib target**：`Cargo.toml` 增加 `[lib]`，模块声明与 `AppState` 从 `main.rs` 移入 `src/lib.rs`（design.md §6 本就规划 desktop 与 headless agent 共享引擎，此改造同时服务两者）。
2. **EventSink 抽象**：把 AppHandle 事件发射收敛为一个接缝：

```rust
pub trait EventSink: Send + Sync {
    fn emit(&self, event: &str, payload: serde_json::Value);
}
// TauriSink(AppHandle)：应用内，转发窗口事件
// CollectSink：归属 smoke target（不编译进用户二进制），收集到日志/结果文件
```

`jobs.rs`/`lifecycle.rs`/`update.rs` 的 `&AppHandle` 参数改为 `&dyn EventSink`；`catalog.rs` 的 `Option<&AppHandle>` 同步替换。这是唯一需要动引擎的地方。

3. **harness 上下文构造**：容器内用临时目录构造 `db_path`/`app_data_dir`/`install_root`；`probe::collect()` 在容器内运行（真实探测容器发行版）；resolver 传显式 `method_id` + 对应 `allow_advanced/allow_elevation`，保证测的是目标方法。

### 5.2 组件结构

单一二进制 `smoke`（bin target `src/bin/smoke/main.rs`，依赖 easyai lib；`required-features = ["smoke"]` 门控，默认不构建，见 §5.8），两个角色：

```
smoke
├── smoke run（宿主编排器）
│   ├── 矩阵展开：recipe × image × mode × injection
│   ├── 每格 docker run --rm（全新容器；超时/内存/CPU 上限）
│   ├── 资产缓存卷 + fixture 目录挂载 + GITHUB_TOKEN
│   └── 收集各格 result.json → 汇总报告（md/json）+ 退出码
└── smoke drive（容器内驱动器）
    ├── 上下文：临时 db/app_data/install_root + probe
    ├── 引擎适配：lifecycle::{install → start → stop → uninstall}
    │   （EventSink = CollectSink；job log 沿用 jobs.rs 现有格式）
    ├── 快照：install 前 / uninstall 后的文件系统 + 包数据库 + docker 清单
    ├── 断言：F2 矩阵逐项执行
    └── 输出：/result/result.json + 分阶段日志
```

本地优先：开发者本机 `smoke run catalog/ollama.json --image ubuntu:24.04`（有 docker 即可）与 CI 跑的是同一二进制、同一命令。不存在只在 CI 里才有的测试逻辑。

### 5.3 CLI 设计

```
smoke run <recipe.json>... [--method <id>] [--image <img>]... [--mode pinned|live]
          [--inject network-cut|cancel|health-timeout|bad-exit] [--fixtures <dir>]
          [--timeout <dur>] [--report <path>]
smoke drive <recipe.json> [--method <id>] --result-dir /result [--inject ...]
smoke record <repo-url> --out <fixtures-dir> [--asset <name>]... [--inference]  # F5：录制 API 响应与资产；--inference 追加推断链输入
smoke infer [--corpus <dir>] [--report <path>] [--baseline <path>] [--update-baseline]  # 离线推断回归语料
smoke convert <input-dir> --out <catalog-dir> [--report <path>]   # Phase 3：包管理元数据 → recipe（lint + 冒烟双闸门）
smoke generate <repo-url> --out <review-dir> [--report <path>] [--prompt <path>]
               [--response <path>] [--fixtures <dir>] [--endpoint <url>] [--model <name>]
                                               # Phase 4：制作期 LLM 生成 → lint + 冒烟闸门 → 待审核候选
smoke catalog-index --recipes <dir> --out <index.json> --signature <index.json.sig>
               [--key-file <path>] [--generated-at <stamp>]   # 生成并 Ed25519 签名社区 catalog 索引
smoke catalog-verify <index.json> <signature>             # 用 pinned 公钥验证索引
smoke catalog-sync --app-data <dir> [--index-url <url>] [--signature-url <url>]
               [--recipe-base-url <url>] [--fixtures <dir>]   # 客户端拉取/验证/缓存签名 catalog
smoke stamp <recipe.json> <result.json>...   # result.json → recipe.verification.scopes
smoke drift --current <summary.json> [--previous <summary.json>]
            [--catalog <dir>] [--stamp] [--issue-body <path>]   # L3 漂移与 stale 标记
```

`smoke run` 的 `--image host` 可在宿主机直接执行 `smoke drive`，便于本地调试与单测。

### 5.3.1 推断回归语料库（ROADMAP Phase 2）

`tests/fixtures/inference/` 存放推断链（`catalog` / `readme_infer` / `start_detect` / `usage_infer`）的离线回归语料：

- `corpus.json`：`cases`（仓库维度 + 期望 `methods`/`launch`/`category`/`cli`）与 `start_cases`（`--help` fixture 脚本的启动命令、health、detach、stop 期望）。
- `repos/<owner>-<repo>/`：由 `smoke record --inference` 录制的 GitHub API 响应、README、tree、commit、清单与 release 资产（含一个归档静态检查样本），按 URL/sha256 索引，经 `ArtifactSource` 接缝离线回放。
- `start/*.sh`：`--help` 输出脚本，供 `start_detect::detect_candidates` 离线回归。

`smoke infer` 逐 case 调用 `catalog::preview_recipe_for_platform`（固定 `linux-x86_64`）并运行 start cases，输出方法选择正确率、启动命令正确率、误报率、health 正确率；同时与 `baseline.json` 逐字段比较，任何期望失败或基线漂移都会以非零退出码失败。修改推断链后：先跑 `smoke infer` 查看差异，确认变化合理后用 `--update-baseline` 提交新基线（`--report <path>` 输出完整 JSON 报告）。全程无网络访问。

### 5.3.2 包管理元数据转换器（ROADMAP Phase 3）

`smoke convert` 是制作期的一次性离线转换工具，复用 winget-pkgs、Homebrew formulae、Scoop bucket 中人工维护的安装/卸载/版本知识，零 per-app 代码生成 recipe：

- **输入发现**：递归扫描输入目录；`*.rb` 视为 Homebrew formula（跳过 cask 与 `disable!`，解析 `desc`/`homepage`/`bin.install*`/`depends_on macos:`/`depends_on arch:`）；`*.json` 视为 Scoop manifest（`version`/`description`/`homepage`/`architecture`/`bin`，含 `architecture.*.bin`，按路径中的 `main`/`extras` 推断 `package.tap`）；`*.yaml`/`*.yml` 按父目录归组为 winget manifest（合并 version/installer/locale，读取 `PackageIdentifier`/`PackageVersion`/`PackageName`/`ShortDescription`/`PackageUrl`/`Commands`/`Installers[].Architecture`）。
- **映射**：每个工具生成一个 recipe，`methods` 为 `package-manager`（`brew` / `winget` / `scoop`），`version.type = "registry"`（`src/update.rs` 已支持按 brew/winget/scoop 查询最新版本），`uninstall.native = true`；`usage` 由 homepage 与可执行文件生成。跨来源按归一化 id 合并为多方法 recipe（如 `claude-code` 合并 scoop 与 winget），同 method id 但包不同的冲突会使该 id 整体失败。
- **双闸门**：候选 recipe 先写临时目录 → `lint`（内嵌 `schema/recipe.schema.json`）→ 对每个 method 运行 `smoke drive --image host --mode pinned`。pinned 模式下 brew/winget/scoop 由 PATH 前置的 stub 脚本模拟（安装时创建可执行文件、卸载时删除、查询输出版本），并断言实际调用了预期的 install/uninstall 命令；全部通过后才原子写入 `--out`，任何失败只进入 `report.failed`，不污染 catalog 且退出码非 0。
- **fixtures 与回归**：`tests/fixtures/converter/` 保存录制好的 brew/scoop/winget 元数据快照；`tests/converter.rs` 离线重放转换并断言生成结果与 `catalog/` 一致，以及冲突输入不会写入输出目录。当前 58 个 AI 工具经转换进入 `catalog/`（含多来源合并后的方法）。
- **打包隔离**：实现位于 `src/bin/smoke/convert.rs`，仅随 `--features smoke` 编译，不进入用户产物（§5.8）。

### 5.3.3 LLM recipe 生成管线（ROADMAP Phase 4.1–4.3）

`smoke generate` 只在制作期运行，运行期应用与安装路径永不调用 LLM：

- **prompt 构建**：读取仓库元数据（`github::repo_summary`）、最新 release tag/资产、仓库文件清单（最多 300 项）和 README（最多 16000 字符），连同完整 `schema/recipe.schema.json` 与安全/格式约束拼成确定性 prompt（`--prompt <path>` 可落盘，报告记录 `prompt_sha256`）。
- **LLM 调用**：支持 OpenAI-compatible `/chat/completions`（`--endpoint` / `EASYAI_LLM_ENDPOINT` / `OPENAI_BASE_URL`、`EASYAI_LLM_API_KEY` / `OPENAI_API_KEY`、`--model` / `EASYAI_LLM_MODEL` / `OPENAI_MODEL`，`temperature: 0`、`response_format: json_object`）；`--response <file>` 可回放录制的 chat completion 或原始 recipe JSON，用于离线测试。
- **安全规则**：`lint` 在 schema + 语义校验之外拒绝提权程序（`sudo`/`pkexec`/`doas`/`su` 等）、危险系统命令（`mkfs*`/`dd`/`fdisk`/`mount`/`reboot` 等）、shell 内联执行、shell 元字符、递归/强制 `rm`、保护路径、越界卸载路径、非应用边界的 host mount、未知 script shell 与绝对/`..` 构建前缀。
- **共享闸门**：候选 recipe 反序列化 → recipe id 安全检查 → 临时目录 → `lint`（内嵌 schema + 安全规则）→ 对每个 method 运行 `smoke drive --image host --mode pinned`；全部通过才原子写入 `--out/<id>.json`，报告 `status: passed` 且 `review_required: true`。任何 lint/冒烟失败写入 `rejected`/`invalid`，不污染输出目录，退出码非 0。`smoke convert` 复用同一 `gate::write_and_gate`。
- **测试**：`tests/fixtures/generate/` 保存录制的 GitHub 响应、README 与 LLM 响应；`tests/generate.rs` 离线验证“生成 → 校验 → 冒烟 → 待审核”以及拒绝路径。

### 5.3.4 独立签名 catalog（ROADMAP Phase 4.4）

- 仓库侧流程、索引格式与签名/验证细节见 [catalog-repo.md](catalog-repo.md)；模板位于 `catalog-repo/`（PR 模板、`gate.yml` 冒烟闸门、`sign.yml` 签名工作流）。
- 客户端侧实现在 `src/signed_catalog.rs`：pinned Ed25519 公钥验证 detached 签名 → 校验索引字段与路径安全 → 逐个校验 recipe sha256/schema → 原子写入 `<app-data>/catalog/community/` 并清理未在索引中的旧条目；任何失败都不改动已有缓存。`sync_community_catalog` 是显式 Tauri 命令（Settings → Catalog），常规 `entries`/`find`/安装/启停完全离线。
- `tests/fixtures/signed_catalog/` 保存由 pinned 公钥对应私钥签名的索引与 recipe，`tests/signed_catalog.rs` 离线验证签名、校验和拒绝与客户端缓存激活。

### 5.4 容器编排

- 基础镜像矩阵起步：`ubuntu:24.04`、`debian:12`、`fedora:latest`（覆盖 apt/dnf 与 glibc 差异）；alpine（apk/musl）后续。
- 容器类安装方法：挂宿主 `/var/run/docker.sock`（或 dind），单元格单独标记。
- 包管理器方法需要 root/sudo：容器内以 root 运行，正好覆盖 elevation 路径。
- 每格超时（安装默认上限 15 分钟，recipe 可覆写）；`--memory`/`--cpus` 防失控构建。
- 断言失败不重试；仅网络抖动允许一次重试。失败上传 job log + 残留清单。
- 并行冲突保护：`smoke run` 对 `--result-root` 持有排他 advisory 锁（`.smoke-run.lock`，flock，进程退出自动释放），并发启动第二个 run 会直接报错；容器名带进程 id（`easyai-smoke-<cell_id>-<pid>`），不同 result-root 的并发 run 也不会撞名。

### 5.5 fixture 接缝与网络注入

pinned 模式需要引擎离线消费录制产物。两个选项：

- **推荐：薄 ArtifactSource 接缝**——在 `github.rs`/下载层引入可替换的产物来源（默认网络；fixture 模式读目录，按 URL/sha256 索引）。改动小、确定性强、无 MITM 复杂度。**引擎 lib 只暴露接缝（trait/注入点）；fixture 读取实现归属 smoke target**，不编译进用户二进制（§5.8）。
- 备选：本地回放代理（利用 `proxy.rs`）——不改引擎但 HTTPS 回放需 MITM 证书，复杂度高，不推荐起步采用。

网络注入复用同一接缝：fixture 模式下"断网"= 接缝返回错误；live 模式下 = `docker network disconnect`。取消注入由驱动器经 JobManager 在下载中途触发；health 超时用 blackhole URL 覆写。

### 5.6 result.json 结构

```json
{
  "recipe_id": "ollama", "method_id": "release-linux",
  "platform": "linux-x86_64", "method_kind": "release",
  "image": "ubuntu:24.04", "mode": "pinned", "injection": null,
  "phases": [{ "name": "install", "status": "pass", "duration_ms": 41230, "log": "install.log" }],
  "assertions": [{ "name": "uninstall.app_dir_removed", "pass": true, "detail": "" }],
  "residue": [],
  "verified_scope": "linux-x86_64 / ubuntu:24.04 / release",
  "verdict": "pass"
}
```

`verified_scope` 是 UI 验证徽章的数据来源：冒烟通过只声明该范围，不暗示全平台。

数据流：`smoke stamp <recipe.json> <result.json>...` 将通过的 result 写入 recipe 的 `verification.scopes`（按 platform/image/method_id 去重）；nightly 的 `smoke drift` 在 live 失败时写入 `verification.stale`（`{since, reason, issue_url}`），恢复通过后清除，并可同时 `--stamp` 刷新 live scope。运行期 `AppSummary`/`AppDetail` 暴露 `verificationScopes` 与 `verificationStale`，应用详情显示 Verified 范围徽章或 Stale 警告。该字段区别于 `Provenance.verified`（启动契约级）与 `Usage.inferred`。

### 5.7 CI 三层工作流（GitHub Actions）

| 层 | 文件 | 触发 | 内容 |
|---|---|---|---|
| L1 快速门禁 | `ci.yml` | 每个 PR/push | `cargo fmt --check` / `clippy` / `cargo test`（含推断 fixture 回归）+ vitest + recipe schema lint；Windows/macOS runner 仅 `cargo check`（当前生命周期为 Unix 实现，如实限定） |
| L2 冒烟门禁 | `smoke.yml` | PR 触碰 `src/methods.rs`、`resolve.rs`、`catalog.rs`、`readme_infer.rs`、`start_detect.rs`、`usage_infer.rs`、`catalog/**`、fixtures；可手动 dispatch | pinned 模式小矩阵（ollama + 代表导入件）；引擎二进制构建缓存 + 资产缓存；GITHUB_TOKEN 防限流；失败上传日志 artifact |
| L3 nightly 巡检 | `nightly.yml` | schedule（每日） | live 模式全 catalog；与上次结果 diff（`smoke drift`）；失败 → 标记 recipe stale + 自动开 issue 附日志 + 提交 catalog 元数据；产出每 recipe 状态表 |

核心决策：**PR 确定性与 nightly 活性分离**（pinned vs live）。不分离则 PR CI 随上游变化随机红绿，很快被忽略。

### 5.8 打包隔离（用户产物边界）

用户安装包 = `easyai` 应用二进制 + 前端产物 + `tauri.conf.json` 声明的资源。harness 与 CI 的一切不得进入该产物：

| 对象 | 隔离手段 |
|---|---|
| CI 工作流（`.github/workflows/`） | 仓库级文件，天然不进入任何构建产物 |
| `smoke` 二进制 | 独立 bin target，`[[bin]] required-features = ["smoke"]`：默认 `cargo build` / `tauri build` 不构建；CI 显式 `--features smoke`。避免 `src/bin/` 默认全量构建导致 `cargo install --path .` 等路径把 smoke 带出去 |
| CollectSink、fixture 产物源、断言/编排/报告逻辑 | 全部归属 smoke target 的模块（`src/bin/smoke/`），仅在 feature 开启时编译；引擎 lib 只保留 `EventSink` trait 与 `ArtifactSource` 接缝 |
| fixture / 回归语料 / 转换器输入 / 生成响应 / 冒烟报告 | 仓库文件（`tests/fixtures/` 含 `converter/`、`inference/`、`generate/`、`signed_catalog/`），不加入 `bundle.resources`（当前 bundle 无 resources 配置，保持现状） |
| LLM 生成管线（`smoke generate`）与签名工具（`smoke catalog-index`） | 全部位于 smoke target（`src/bin/smoke/generate.rs`、`gate.rs` 及 CLI）；运行期 lib 只保留 `signed_catalog` 的 Ed25519 验证/缓存读取逻辑，签名函数以 `smoke`/测试 feature 门控 |
| 引擎 lib 本身 | **应当**进入用户二进制——它就是产品引擎，不是 harness 代码 |

验收检查（纳入 Phase 1）：

- 默认 `cargo build --release` 的产物中无 `smoke`；`tauri build`  bundle 内无 harness 二进制与 fixture。
- `cargo tree`（默认 features）中 smoke 相关依赖不出现在 easyai 的构建图。
- 引擎 lib 中除 trait 接缝外无 fixture/断言实现代码。

## 6. 不变量与非目标

不变量见 §2。非目标：

- 不覆盖 GPU 路径、GUI 应用、Windows/macOS 生命周期（仅编译检查；后续随 P2-4 扩展）。
- 不自动执行桌面安装包（已有决定，转手工）；compose 构建类容器保留 T4 手工路径。
- 不替代单元测试（快速逻辑反馈仍靠单测）；不替代运行期检查。
- harness 执行路径无 LLM；LLM 只在上游生成候选 recipe，闸门顺序固定：schema → 冒烟 → 人工审核。

## 7. 实施映射（todo/ROADMAP.md Phase 1）

| ROADMAP 任务 | 本文对应 |
|---|---|
| 1.1 引擎改造（lib / EventSink / ArtifactSource / 打包隔离） | §5.1 + §5.5 + §5.8 |
| 1.2 recipe schema linter | §5.7 L1（schema lint） |
| 1.3 通用冒烟驱动器 | §5.2–5.4（smoke run/drive + 编排） |
| 1.4 残留断言 | §4 F2 断言矩阵 |
| 1.5 失败注入 | §4 F3 + §5.5 |
| 1.6 `smoke record` 录制器 | §4 F5 + §5.3 |
| 1.7 CI 三层 | §5.7 |
| 1.8 nightly 漂移巡检 + 隔离机制 | §5.7 L3 + §4 F7 |
| 1.9 验证元数据数据流 | §5.6（verified_scope） |