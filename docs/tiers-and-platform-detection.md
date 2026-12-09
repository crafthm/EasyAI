# 安装档位（T0–T4）与平台支持判定

本文说明 EasyAI 导入 GitHub 仓库时如何判断安装档位，以及如何判断目标平台。档位不再按
`MethodKind` 机械映射，而是从**用户安装、使用和维护的成本**出发划分。平台维度只考虑
**Linux / Windows / macOS**，与 `probe::platform_id_for` 接受的值一致。

## 1. 档位定义（用户视角）

### 1.1 评价维度

- **安装成本**：是否需要终端、额外运行时、root 权限或编译工具链。
- **使用成本**：是否自动进入 PATH/桌面菜单，是否自动启动服务，是否需要手工配置。
- **维护成本**：是否支持统一更新、干净卸载、版本回滚，是否容易产生依赖冲突。
- **风险**：是否需要提权、是否来自可信官方渠道、失败后是否容易恢复。

档位是默认偏好，不是对软件质量的评价；最终选择还应结合应用形态（桌面应用/服务端应用）和
本机已具备的运行时。

### 1.2 五档划分

| Tier | 用户语义 | 判断标准 | 典型方式 |
|---|---|---|---|
| T0 | 开箱即用 | 免安装工具、免提权，解压或点击即可运行；删除目录/标准卸载即可移除 | portable zip、AppImage、用户级桌面安装包 |
| T1 | 一条命令托管安装 | 需要用户级包管理器，但安装/更新/卸载由管理器负责，无需 root | brew、winget、scoop、pip/uv、npm、cargo、go、用户级 flatpak/snap |
| T2 | 官方预构建，手动维护 | 官方预构建产物，无需编译，但需自行下载、解压、更新和配置 PATH | release `.tar.gz`/`.zip`/`.7z`/`.tar.zst` 等归档 |
| T3 | 系统级或运行时依赖 | 需要 root、系统包管理器或额外运行时；更新受发行版/运行时约束 | apt/dnf/pacman/zypper/apk、deb/rpm、系统级 flatpak/snap、Docker/Podman 镜像 |
| T4 | 脚本/社区/源码构建 | 高信任成本或高技术门槛，维护和回滚最难 | `curl \| sh`、社区源/AUR/PPA、source、vcs、Dockerfile build、compose build |

### 1.3 目标渠道映射

| 渠道 / 格式 | 目标档位 | 说明 |
|---|---|---|
| `portable` | T0 | 上游声明的便携包 |
| `universal`（appimage） | T0 | 单文件、用户态运行 |
| `language`（pip/uv/npm/cargo/go） | T1 | 用户级语言包管理器 |
| `package-manager`（brew/winget/scoop） | T1 | 用户级包管理器 |
| `universal`（用户级 flatpak） | T1 | 用户态安装、由商店/运行时维护 |
| `universal`（snap） | T3 | snap 实际为系统级安装，需要提权 |
| `release`（预构建归档） | T2 | 官方构建产物，手动维护 |
| `package-manager`（apt/dnf/pacman/zypper/apk） | T3 | 系统级包管理器，通常需要提权 |
| `universal`（deb/rpm、系统级 flatpak/snap） | T3 | 系统级安装 |
| `container`（预构建镜像） | T3 | 需要 Docker/Podman 等运行时 |
| `script`、社区源/AUR/PPA | T4 | 脚本或社区渠道，信任/可维护性较弱 |
| `source`、`vcs` | T4 | 源码构建或直接 Git 安装 |
| `container`（Dockerfile/compose build） | T4 | 实际执行源码构建 |

> T2 与 T3 的差异不是项目类型，而是**用户态托管**与**系统级/运行时依赖**的差异。同一个项目
> 可以同时发布 brew（T1）、release 归档（T2）和 apt 包（T3），档位用于表达默认偏好。
> 服务端/Web UI 应用使用容器可能比源码构建更省心，可在应用形态维度上调；桌面应用则相反。

无法判定任何可用安装方式的仓库不加档位，导入为 `draft: true`，界面按「无安装方式」呈现。

> 当前自动安装范围：Portable 归档和 AppImage。`.dmg`、`.msi`、`.msix`、`.exe`、`.pkg` 等用户级桌面安装包只会作为平台证据被识别；导入预览会提示需要手工安装，不会自动执行。

## 2. 各档识别信号

### T0 开箱即用

| 证据 | 具体 |
|---|---|
| release 资产 | `*portable*.zip`、`.AppImage`；用户级 `.dmg`/`.msi`/`.msix`/`.exe` 安装包 |
| 声明式清单 | `tauri.conf.json` 的 `bundle.targets`；`electron-builder.*` 的 `win/mac/linux.target`；`forge.config.js` 的 `makers` |
| 归档内容 | `Contents/MacOS/<exe>`（macOS）、`.exe` + 依赖 DLL（Windows）、`usr/bin/<exe>` + `.desktop`（Linux） |

### T1 一条命令托管安装

| 生态 | 证据 |
|---|---|
| Homebrew | `Formula/*.rb`、`Casks/*.rb`、README 的 `brew install` |
| winget | `manifests/*/`（YAML）、`winget install` |
| Scoop | `bucket/*.json`、`scoop install` |
| pip / uv | `pyproject.toml` 的 `[project.scripts]`、`pip install <pkg>` |
| npm | `package.json` 的 `bin`、`npm i -g` |
| cargo | `cargo install <crate>`、`[package] name` |
| go | `go install <module>@latest` |
| 用户级 Flatpak | 用户 scope 的 remote/manifest、`flatpak install --user` |
| Snap | `snap install`，实际为系统级安装 |

### T2 官方预构建，手动维护

- 可解包归档：`.tar.gz`、`.tar.zst`（不含 `.pkg.tar.zst` 等发行版包）、`.tgz`、`.zip`、`.7z`、`.tar`；
- 资产名含平台词：`linux`、`gnu`、`musl`；`windows`、`win32`、`win64`、`mingw`、`msvc`；
  `macos`、`mac`、`darwin`、`osx`、`apple`；
- 有发布版本/校验和，但没有包管理器或安装脚本，需要用户自行解压和更新。

### T3 系统级或运行时依赖

- 系统包管理器：apt、dnf、pacman、zypper、apk；仅官方仓库；
- 系统级安装包：`.deb`、`.rpm`、`.pkg.tar.zst`；系统 scope 的 Flatpak/Snap；
- 容器：`docker pull <registry>/<image>:<tag>`、`compose.yaml` 中引用现成 `services.*.image:`；
- 运行依赖明确：Docker、Podman、NVIDIA Container Toolkit 等。

### T4 脚本/社区/源码构建

- 仓库根有 `install.sh`、`install.ps1`、`scripts/install.sh`；
- README 出现 `curl … | sh`、`iwr … | iex`；
- 第三方 tap、AUR `PKGBUILD`、`*.spec` 等社区源；
- 只有语言项目结构、无任何二进制或包发布：`Cargo.toml` + `[[bin]]`、`CMakeLists.txt` +
  `add_executable`、`package.json` + `build`、`pyproject.toml` + `[build-system]`；
- `source` / `vcs` 方法的 `source.git` 与 `build.commands`；
- `Dockerfile` / `Containerfile` / compose 的 `build:` 段（需要构建镜像）。

## 3. 平台判定规则

判定分两类信号：

1. **格式优先**：安装包格式本身已确定操作系统，不依赖文件名中的平台词。
2. **关键词兜底**：仅在格式无法确定平台时才读取名称中的 token。

### 3.1 由扩展名直接确定平台

| 扩展名 | 平台 | 示例 |
|---|---|---|
| `.deb` `.rpm` `.AppImage` `.snap` `.flatpak` | linux | `Foo_1.2_amd64.deb` |
| `.exe` `.msi` `.msix` | windows | `Foo-Setup.exe` |
| `.dmg` `.pkg` `.app` | macos | `Foo-1.2.dmg` |

### 3.2 名称 token

| 平台 | token |
|---|---|
| linux | `linux`、`gnu`、`musl`、`appimage`、`deb`、`rpm`、`flatpak`、`snap` |
| windows | `windows`、`win32`、`win64`、`win`、`mingw`、`msvc`、`exe`、`msi` |
| macos | `macos`、`mac`、`darwin`、`osx`、`apple`、`dmg`、`pkg`、`universal`（仅当无其他平台词） |

架构 token：

| token | 架构 |
|---|---|
| `universal`、`universal2` | 双架构：`x86_64` + `aarch64` |
| `aarch64`、`arm64`、`arm64e` | `aarch64` |
| `x86_64`、`amd64`、`x64` | `x86_64` |
| `i386`、`i686`、`x86` | `x86_64`（兼容） |
| `riscv64`、`loongarch64`、`ppc64le`、`s390x`、`mips64el`、`armv7`、`armhf`、`386` 等 | 不在目标平台内，跳过 |

**关键规则：**

- 架构 token 必须作为独立词出现（例如 `farm` 不会命中 `arm`）；
- 只要出现任意已知架构 token，就不再做 `x86_64` 兜底；未知架构会被排除；
- 仅当名称完全没有架构标记时，才按 `x86_64` 兜底。

### 3.3 各档平台矩阵

| Tier | linux | windows | macos | 架构来源 |
|---|---|---|---|---|
| T0 便携/AppImage | `.AppImage` | `*portable*.zip`、`.exe`/`.msi`/`.msix` | `.dmg`/`.pkg`/`.app` | 资产名 + 归档内容 |
| T1 brew | — | — | 支持 | 无架构区分 |
| T1 winget/scoop | — | 支持 | — | 无架构区分 |
| T1 pip/npm/cargo/go | 支持 | 支持 | 支持 | 无架构区分 |
| T1 flatpak/snap（用户级） | 支持 | — | — | 无架构区分 |
| T2 release 归档 | `linux`/`gnu`/`musl` | `windows`/`win32`/`win64`/`mingw`/`msvc` | `macos`/`darwin`/`osx` | 资产名，缺省 `x86_64` |
| T3 deb/rpm | 支持 | — | — | 资产名 |
| T3 apt/dnf/pacman/zypper/apk | 支持 | — | — | 通常多架构 |
| T3 容器（预构建镜像） | 支持 | 支持 | 支持 | 不查 manifest，声明全架构 |
| T4 install.sh | 支持（脚本含 `Darwin` 时加 macos） | — | 视内容 | 无 |
| T4 install.ps1 | — | 支持 | — | 无 |
| T4 source/vcs | 支持 | 支持 | 支持 | 全架构，标记 advanced |
| 无安装方式（draft） | 不可装 | 不可装 | 不可装 | — |

## 4. 当前实现状态

### 4.1 档位映射

`src/resolve.rs` 的 `tier_for` 已按上面的目标划分同步：

| 渠道 | 档位 | 说明 |
|---|---|---|
| `portable`、`universal`(appimage) | T0 | 解压或点击即可运行 |
| brew/winget/scoop、language | T1 | 用户级托管安装 |
| 用户级 flatpak/snap | T1 | 需要 `method.universal.scope = "user"` |
| release 归档 | T2 | 官方预构建产物，手动维护 |
| apt/dnf/pacman、deb/rpm、系统级 flatpak/snap | T3 | 系统级安装 |
| 预构建容器镜像 | T3 | 需要 Docker/Podman 等运行时 |
| install script、社区源 | T4 | 信任/可维护性较弱 |
| source/vcs | T4 | 源码构建或直接 Git 安装 |
| Dockerfile/compose build | T4 | 按源码构建表达；导入器暂无独立构建类型 |

`UniversalSpec.scope` 区分用户级与系统级安装：未声明时按系统级 T3 处理。GitHub release
资产生成的 flatpak 方法标记为 `user`（下载后以 `--user` 安装），snap 方法标记为 `system`。

### 4.2 资产识别现状

`src/catalog.rs` 中与平台判定相关的两个函数：

- `asset_rank(name)` 识别可解包归档（`.tar.gz`、`.tar.zst`、`.zip`、`.7z`、`.tar`）以及
  `.AppImage`、`.deb`、`.rpm`、`.flatpak`、`.snap` 等可直接安装的原生包；
  `.dmg`、`.msi`、`.pkg` 等暂只用于推断平台；
- `platforms_for_asset(name)` 要求名称含平台词；缺少架构词时按 `x86_64` 兜底，出现未知架构
  token 时排除该资产。

导入流程的现状：

| 场景 | 结果 |
|---|---|
| 有归档且有本机平台 | 每个可解包归档生成一个方法（`release` 或 `portable`） |
| 有 AppImage/deb/rpm/flatpak/snap | 生成对应的 `universal` 方法，按本机包管理器判定可用性 |
| 有归档但无本机平台 | 生成其他平台的方法，`supported = false` |
| 无归档、仅原生安装包 | `draft = true`，界面提示需手工安装 |

## 5. 导入时的平台可用性提示

导入预览（`RecipePreview`）包含机器与可用性字段：

| 字段 | 含义 |
|---|---|
| `platform` | 当前机器平台 id，如 `linux-x86_64` |
| `supported` | 是否存在支持本机的可用安装方式 |
| `detectedPlatforms` | 从 release 资产推断出的全部平台 |
| `unusable` | `true` 时不可导入，例如仓库不是可运行软件 |
| `hint` | 面向用户的一句话说明，说明原因与建议 |

判定顺序：

1. 若 recipe 声明了方法，且存在 `when` 匹配本机平台的方法 → 可用；
2. 若声明了方法但不匹配本机 → 不可用，提示「该仓库只为 X 提供安装包」；
3. 若没有任何方法（draft）且 release 资产推断不出平台 → 不可用，提示
   「未找到可执行安装产物，可能不是可运行软件」；
4. 若 draft 但推断出其他平台 → 不可用，并列出该仓库支持的平台。

仅在 `unusable = false` 时允许点击「Add to catalog」，避免把插件的资源包或纯库作为应用加入
目录。
