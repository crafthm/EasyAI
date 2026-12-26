# Import application: Fetch 安装方式分析

状态：implementation reference

本文记录 `Import application` 对话框中点击 `Fetch` 后，EasyAI 如何从 GitHub 仓库元数据、
最新 Release 资产和仓库 README 推断安装方式，并把结果组织成界面可选的 `Install method`。
文档描述当前实现，不包含新的设计建议。

## 1. 入口与调用链

`Fetch` 按钮位于 `src/ui/src/components/ImportDialog.tsx:130`。点击或在 URL 输入框按 Enter 会调用
`handlePreview()`（`src/ui/src/components/ImportDialog.tsx:29`）：

1. trim 用户输入的 URL；为空时提示输入 GitHub 仓库 URL；
2. 清空上一次预览、错误和已选安装方式；
3. 调用 `previewRecipe(value)`；
4. 保存返回的 `RecipePreview`，并把 `methodOptions[0]` 设为默认选择。

前端 `previewRecipe()` 位于 `src/ui/src/api/apps.ts:341`，通过 Tauri `invoke('preview_recipe', { url })`
进入 Rust 命令层 `commands::preview_recipe()`（`src/commands.rs:423`）。

完整调用链：

```text
ImportDialog.handlePreview()
  -> apps.previewRecipe()
  -> commands::preview_recipe()
  -> catalog::preview_recipe()
  -> catalog::preview_draft()
       -> github::repo_summary()
       -> github::latest_release()
       -> usage_infer::infer_release()
       -> github::repo_readme()
       -> readme_infer::infer()
       -> catalog::candidate_recipe()
       -> catalog::Availability::describe()
  -> probe::collect()
  -> load_method_settings()
  -> resolve::method_options()
  -> only available options
  -> RecipePreview.methodOptions
```

`catalog::preview_recipe()`（`src/catalog.rs:1445`）获取当前平台 id 后调用
`preview_draft()`（`src/catalog.rs:1450`）。`latest_release()` 先请求
`https://api.github.com/repos/{owner}/{repo}/releases/latest`；失败（网络错误、403 限流、5xx）
时再请求 `https://github.com/{owner}/{repo}/releases/latest`，从重定向地址取 tag，并读取
`https://github.com/{owner}/{repo}/releases/expanded_assets/{tag}` 解析资产名。该回退拿不到
资产大小（`size = 0`），此时 preview/import 跳过 `usage_infer::infer_release()` 的归档下载探测，
并给出“未检查归档内容”的警告。即使 `usage_infer` 的探测因下载超时等原因失败，它也只追加
warning，不影响已生成的安装方法。

`preview_draft()` / `import_draft()` 只在 `usage_infer::select_asset()` 会选中的归档大小不超过
200 MiB 时调用 `infer_release()`（`inference_archive_inspectable()`，`src/catalog.rs:1495`）。
选中的归档超过上限时直接跳过探测，避免 preview 在下载一个最终无法打开的 190 MB+ 归档上卡住
（例如 t3code 的 `t3-0.1.18-linux-x64.tar.gz`）。命令层最后收集硬件 profile 和用户档位设置，再调用
`resolve::method_options()`（`src/resolve.rs:105`）生成排序后的安装方式选项，并在
`src/commands.rs:433` 中过滤为 `available: true` 的项后返回 UI。

## 2. Fetch 预览阶段产生的数据

`catalog::preview_draft()` 不克隆仓库，也不查找仓库内现成的 Recipe；它只读取 GitHub 仓库摘要、
最新 Release 和少量原始文件，然后构造一个候选 `Recipe`。

| 数据 | 来源 | 用途 |
|---|---|---|
| `RepoSummary` | `github::repo_summary()`（`src/github.rs:228`） | 仓库名、描述、默认分支、主页、logo 等 |
| `ReleaseInfo` / `ReleaseAsset` | `github::latest_release()`（`src/github.rs:203`） | 最新版本 tag 与可下载资产名；API 不可达/限流时回退到 `github.com` release 页 |
| `Inference` | `usage_infer::infer_release()`（`src/usage_infer.rs:38`） | 类别、启动/CLI 使用方式与警告；不直接决定安装方式 |
| README | `github::repo_readme()`（`src/github.rs`）与 `readme_infer::infer()` | 识别 README 中的 npx/npm、pip/uv、包管理器、Docker、Dockerfile 和 Compose 命令 |
| 候选 `Recipe` | `candidate_recipe()`（`src/catalog.rs`） | 合并 Release 资产与 README 方法，并保留 npm manifest fallback |
| `Availability` | `Availability::describe()`（`src/catalog.rs:723`） | `supported`、`detectedPlatforms`、`unusable`、`hint` |
| `methodOptions` | `resolve::method_options()`（`src/resolve.rs:105`） | 当前机器可自动安装的选项，按档位优先级排序 |

预览对象 `RecipePreview` 定义在 `src/catalog.rs:692`，前端镜像类型在
`src/ui/src/api/apps.ts:204`。`method_options` 在 `catalog` 层先保持为空，直到 Tauri 命令层填入本机
选项；因此它表示的是**当前机器可自动安装的候选方法**，而不是仓库发布的全部方法。

## 3. 安装方式生成逻辑

核心函数是 `candidate_recipe()`（`src/catalog.rs:1813`）。它按以下顺序分析。

### 3.1 Release 资产筛选

对最新 Release 的每个资产调用 `asset_rank()`（`src/catalog.rs:2221`）：

1. `is_distributable()`（`src/catalog.rs:2204`）先排除 checksum、签名、delta、source、symbols、
   debug 等非可安装产物；
2. 归档被识别为 `Packaging::Archive`，优先级从高到低为：
   `.tar.gz` / `.tgz`（0）、`.tar.zst`（1）、`.zip`（2）、`.7z`（3）、`.tar`（4）；
3. `.deb`、`.rpm`、`.appimage`、`.snap`、`.flatpak`、`.exe`、`.msi`、`.dmg`、`.pkg` 被识别为
   `Packaging::Installer`，rank 为 5；
4. 其他格式不进入候选方法，但仍可能参与平台推断（如果资产可分发且能识别 OS/架构）。

归档排在安装包之前，是因为归档可以解压到应用目录，不要求系统安装器或提权。

### 3.2 平台推断

每个候选资产调用 `platforms_for_asset()`（`src/catalog.rs:2329`），生成 `os-arch` 平台 id：

- `asset_os()`（`src/catalog.rs:2254`）先按扩展名确定 OS，例如 `.deb`/`.rpm`/`.AppImage` 为 Linux，
  `.exe`/`.msi`/`.msix` 为 Windows，`.dmg`/`.pkg`/`.app` 为 macOS；
- 扩展名无法决定时，才从文件名 token 推断 OS；
- `asset_archs()`（`src/catalog.rs:2289`）按独立 token 识别架构：`universal`/`universal2` 覆盖
  `x86_64 + aarch64`，`aarch64`/`arm64` 进入 `aarch64`，`x86_64`/`amd64`/`x64`/`i386` 等进入
  `x86_64`；
- 出现 RISC-V、LoongArch、ARM 32 位等其他已知架构 token 时，资产不覆盖目标平台；
- 完全没有架构 token 时按 `x86_64` 兜底；
- token 必须是独立词，避免 `farm` 误命中 `arm`。

一个资产可以产生多个平台候选；同一资产下载名会通过 `versioned_asset()`（`src/catalog.rs:2345`）
把 Release tag 中的具体版本替换为 `{version}` 模板。

### 3.3 归档生成 Release / Portable 方法

`Packaging::Archive` 的资产生成一个方法：

- `method_kind()`（`src/catalog.rs:2017`）在资产名含 `portable` 时生成 `MethodKind::Portable`（T0），
  否则生成 `MethodKind::Release`（T2）；
- `release_method()`（`src/catalog.rs:2068`）把资产绑定到该方法的单个平台，设置
  `when.os` / `when.arch`、`github-release` 版本来源、下载模板和不托管的卸载配置；
- 同一平台存在多个归档时会保留多个方法。方法 id 以
  `<kind>-<platform>-<archive suffix>` 为基础，重复时追加 `-2`、`-3` 等后缀；
- `prefer` 为 `80 - rank`，所以归档格式更友好、排名更靠前的资产优先级更高。

### 3.4 可直接安装的原生包生成 Universal 方法

`installer_format()`（`src/catalog.rs:2041`）只把 `.appimage`、`.deb`、`.rpm`、`.flatpak`、`.snap`
转换成可自动生成的 `universal` 格式：

| 格式 | 方法约束 | 提权 | scope |
|---|---|---|---|
| AppImage | 无 manager | 否 | 无 |
| deb | `apt-get` | 是 | 无 |
| rpm | `dnf` | 是 | 无 |
| flatpak | `flatpak` | 否 | `user` |
| snap | `snap` | 是 | `system` |

`universal_method()`（`src/catalog.rs:2118`）生成 `MethodKind::Universal` 方法，并把格式、资产模板、
scope、GitHub Release 版本来源写入 `UniversalSpec`。`.exe`、`.msi`、`.dmg`、`.pkg` 虽然会被
`asset_rank()` 识别为 Installer，但当前 `installer_format()` 不生成可自动执行的方法。

### 3.5 无法自动执行的 Installer

如果资产是 `Packaging::Installer`，但没有对应的 `installer_format()`，代码会：

- 把该平台计入 `detected_platforms`；
- 标记 `installer_only = true`；
- 不生成安装方法。

这样界面仍能看到“项目发布了哪些平台”，但不会把只能手工点击的 `.exe`/`.dmg`/`.msi`/`.pkg`
伪装成 EasyAI 可自动安装的方法。

### 3.6 npm fallback

`probe_npm_package()` 是 manifest 层的兜底探测，只有在 Release 和 README 都没有产生方法时才会调用
（`src/catalog.rs`）。它按顺序读取：

```text
package.json
cli/package.json
packages/cli/package.json
server/package.json
packages/server/package.json
packages/core/package.json
```

如果这 6 个路径都没有可发布 manifest，`probe_npm_package()` 再通过
`github::repo_manifest_paths()`（`src/github.rs:341`）从仓库树里查找
`apps/*/package.json` 与 `packages/*/package.json`（按路径排序，目录名与仓库名一致的优先），
适配 `apps/server` 这类 monorepo 布局（例如 t3code 的 `apps/server/package.json` 发布 `t3`）。

`npm_package_from_manifest()`（`src/catalog.rs:1709`）接受满足以下条件的第一个 manifest：

- `private` 不是 `true`；
- `name` 非空且不是相对/绝对路径；
- `bin` 存在，且能归一化出命令名。

`npm_method()`（`src/catalog.rs:1761`）生成 `MethodKind::Language`（T1）方法，面向
Linux、macOS、Windows，不限制架构，并把可执行文件路径记录为
`{install_dir}/node_modules/.bin/{bin}`。Release 有可安装方法时不会追加 npm，因为已经存在的官方
下载比 registry 猜测更确定。

### 3.7 README 安装方式分析

README 与 Release 是并列的证据源，而不是“Release 没有方法时才看”的兜底。`candidate_recipe_for_repo()`
会防御性读取根 README：404 视为没有 README，限流或网络错误只记录警告，不影响 Fetch 继续生成
Release 方法。README 最多读取 128K 字符，并在解析前去除围栏代码块、提示符和常见 Markdown 包装。

`readme_infer::infer()` 只识别白名单命令并映射为结构化 `Method`，不会执行 README 原文：

- `npx`、`npm install -g` → `Language/npm`；
- `pip`、`pipx`、`uv tool install`、`uvx` → `Language/python`；
- `brew`、`winget`、`scoop`、`choco` → `PackageManager`；
- `docker run`、`docker pull` → `Container`，要求镜像带 tag 或 digest；
- `docker build` → `Container` 的 `container_build` 模式，要求仓库存在 Dockerfile；
- `docker compose up` → `Container` 的 `compose` 模式，要求仓库存在 compose 文件。

README 方法会和 Release 方法一起合并，按渠道身份去重，但不同渠道会同时保留。例如一个项目同时
有 Linux Release 归档和 README 中的 npx、Docker Compose，三者都会进入 `Recipe.methods`，最终由
`resolve::method_options()` 按本机环境与 T0–T4 档位筛选排序。Dockerfile 和 Compose 方法会固定到
仓库 commit（无法取得时退回默认分支），checkout 和路径均限制在应用目录内。

### 3.8 draft 与警告

如果上述流程最终仍没有方法：

- `recipe.draft = true`；
- 添加“最新 Release 没有 EasyAI 可安装的归档”警告；
- 若 `installer_only = true`，追加“只有安装包，需要手工安装”的提示。

如果只找到 npm fallback，还会提示安装方式是从 `package.json` 猜测的，并在 manifest 声明
`engines.node` 时提示所需 Node 版本。

## 4. 本机可用安装方式的筛选与排序

`commands::preview_recipe()` 在 `catalog::preview_recipe()` 返回后补充三层信息：

1. `probe::collect()`（`src/probe.rs:52`）收集当前机器的 OS、架构、GPU、运行时、包管理器、
   工具链、RAM 和磁盘等 profile；
2. `load_method_settings()`（`src/commands.rs:36`）读取用户保存的 `method_tiers` 设置；默认顺序为
   `T0, T1, T2, T3, T4` 且全部启用；
3. `resolve::method_options()`（`src/resolve.rs:105`）筛选并排序方法。

`method_options()` 的规则：

1. 只保留 `method.when` 匹配当前 OS/架构的方法；
2. 只保留当前启用的档位；
3. 对每个方法调用 `hard_filter()`（`src/resolve.rs:303`），检查 GPU、runtime、package manager、
   toolchain、RAM、磁盘、提权、advanced、档位开关和用户指定方法；
4. 生成 `MethodOption`，其中 `available` 表示当前机器能否立即执行，`reason` 是不可用原因；
5. 先按用户配置的档位顺序排序，再按方法 `prefer` 降序，最后按 method id 排序。

Fetch 返回 UI 前会再次过滤 `available`，所以对话框的 `Install method` 下拉框默认只显示当前机器
能够自动安装的选项。档位语义与渠道映射见
[tiers-and-platform-detection.md](tiers-and-platform-detection.md)。

## 5. UI 展示与导入衔接

`ImportDialog` 收到 `RecipePreview` 后：

- `methodOptions` 为空时不显示 `Install method` 下拉框；
- 非空时显示 `tier · label`，并默认选择排序后的第一个选项；
- `unusable` 时显示 `hint`，且 `Add to catalog` 被禁用；
- `conflict` 表示目录中已有同 ID 的 Recipe，也不能继续导入。

点击 `Add to catalog` 会调用 `importRecipe()`（`src/ui/src/api/apps.ts:349`）并传入预览的
`sourceUrl`、`sha256` 和已选 `methodId`。后端 `catalog::import_draft()`（`src/catalog.rs:1506`）会重新
构建候选 Recipe，重新计算并比对 SHA-256，拒绝重复 ID、不可用 Recipe 或不存在的 method id，最后把
选择写入 `recipe.default_method_id` 并原子保存到
`<app-data>/catalog/imported/<id>.json`。这意味着预览后仓库或 Release 发生变化时，导入不会使用过期的
安装方式分析结果。

## 6. 可用性提示

`Availability::describe()`（`src/catalog.rs:723`）根据生成的方法和 `DraftAnalysis` 决定：

- 有方法且 `when` 匹配当前平台：`supported = true`；
- 有方法但不匹配当前平台：`unusable = true`，提示该应用只支持其他平台；
- 无方法且发现其他平台安装包：提示“只发布安装包，EasyAI 不能自动安装”；
- 无方法但 Release 有资产：提示“只有数据文件，没有可运行产物”；
- 无方法且没有可分发资产：提示“可能是库、插件或非可运行应用”。

`detectedPlatforms` 来自 Release 资产推断结果；如果资产没有提供平台信息，则退回 Recipe 声明的
`platforms`。这些提示用于解释“为什么不给安装方式”，而不是替代具体资产的平台判定。

## 7. 测试锚点

实现行为由以下测试覆盖：

- `src/catalog.rs:2616` `asset_rank_skips_deltas_and_sources`
- `src/catalog.rs:2629` `installer_formats_decide_the_platform`
- `src/catalog.rs:2688` `installer_only_release_is_reported_as_unusable`
- `src/catalog.rs:2778` `npm_method_records_the_dot_bin_path_and_targets_t1`
- `src/catalog.rs:2862` `candidate_recipe_infers_release_methods_from_assets`
- `src/catalog.rs:2919` `candidate_recipe_keeps_each_archive_and_marks_portable_assets`
- `src/catalog.rs:2983` `candidate_recipe_infers_universal_methods_from_native_assets`
- `src/catalog.rs` `candidate_recipe_merges_readme_methods_with_release_methods`
- `src/readme_infer.rs` README 命令解析测试
- `src/resolve.rs:689` `method_options_are_ordered_and_marked_available`

修改资产分类、平台 token、方法生成或档位筛选逻辑时，应先更新或补充这些测试，再同步本文和
[tiers-and-platform-detection.md](tiers-and-platform-detection.md)。安装渠道的更广泛研究背景见
[install-methods.md](install-methods.md)。
