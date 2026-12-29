# AGENT.md — 墨鱼阅读 (MoyuReader) SDD 与项目接手指南

本文档面向后续接手的 AI Agent 与开发者，概述 **MoyuReader（墨鱼阅读）** 的系统设计（SDD）、目录结构、核心模块边界、前端状态约定与开发验证流程。

---

## 1. 项目概览与技术栈

- **定位**：轻量级自托管电子书阅读器，支持 **EPUB / TXT / PDF** 本地导入、远程书源检索下载、**AI 伴读与人物关系梳理（小说模式）**，以及桌面端**摸鱼模式**。
- **架构原则**：严格前后端一体（服务端渲染 + 原生 JS），无外部数据库、无前端构建打包器（零 Webpack/Vite 依赖）：
  - **后端**：Rust (`axum` + `minijinja` + `reqwest` + `pdf-extract` + `zip` + `scraper`)，位于 `rust/server/`。
  - **前端**：7 个自包含 HTML/CSS/JS 模板，位于 `templates/`，通过 `include_str!` 编译进服务端二进制（源码目录运行时优先读磁盘 `templates/`，独立安装包/Android 自动回退内置副本）。
  - **宿主壳**：Tauri 2 (`desktop/`)，桌面端与 Android 端均直接内嵌 `reader3-server` 进程内运行（`reader3_server::spawn_embedded`），实现单包开箱即用。

---

## 2. 项目结构

```text
MoyuReader/
├── .github/workflows/
│   └── release.yml                 # CI/CD：Windows 安装包 (.exe/.msi) + Android 全架构 Universal APK
├── docs/
│   ├── IMPLEMENTATION.md           # EPUB/TXT 解析管线与跨端移植设计说明
│   ├── READING_EXPERIENCE.md       # 阅读体验设计记录
│   └── images/                     # README 演示动图 (5 个 .gif)
├── templates/                      # 全部 UI 页面（服务端渲染，无前端构建步骤）
│   ├── library.html                # 书库首页（桌面精装封面网格 / 手机微信读书风格 3 列书架）
│   ├── reader.html                 # 阅读器主界面（主题、上下滑动/书籍翻页、小说模式、关系图与时间线）
│   ├── mini.html                   # 桌面端摸鱼模式单句悬浮条
│   ├── companion_admin.html        # 独立角色与关系管理页 (/companion)
│   ├── settings.html               # AI Key 与摸鱼模式设置页 (/settings)
│   ├── sources.html                # 远程书源导入、搜索、收藏与下载 (/sources)
│   └── zlibrary.html               # Z-Library 检索与下载 (/zlibrary)
├── rust/server/
│   ├── Cargo.toml
│   └── src/
│       ├── main.rs                 # CLI 入口（无参启动 Web 服务，传文件离线导入，migrate 迁移旧数据）
│       ├── lib.rs                  # Axum 路由注册、内嵌模板/Logo (/logo.png)、spawn_embedded、API 处理器
│       ├── book.rs                 # 书籍加载、TOC 路径解析、封面调色板 (COVER_PALETTES) 与摘要缓存
│       ├── store.rs                # data/<id>/ 原子持久化（manifest.json / chapters/NNNN.html / meta.json）
│       ├── import.rs               # Web 上传与离线导入统一调度（.epub / .txt / .pdf）
│       ├── epub_import.rs          # EPUB 容器/OPF/TOC/图片/正文管线
│       ├── epub_util.rs / soup.rs / html.rs / html_entities.rs / text.rs
│       ├── txt_import.rs           # TXT 编码检测 (UTF-8/GB18030/BIG5/UTF-16) 与分卷/分章启发式
│       ├── pdf_import.rs           # PDF 纯文本提取 (pdf-extract) 并复用 txt_import 分章
│       ├── legacy.rs               # 旧版 Python book.pkl 迁移兼容
│       ├── companion.rs            # 小说模式数据模型、分卷拆分 (get_volumes)、增量合并 (merge_states)
│       ├── deepseek.rs             # OpenAI 兼容 AI 客户端（读取 settings.rs）
│       ├── settings.rs             # reader3_settings.json 读写（优先级：本地文件 > 环境变量/.env > 默认）
│       ├── book_source.rs / source_rules.rs / source_store.rs / source_download.rs
│       └── zlibrary.rs             # Z-Library 搜索与下载模块
└── desktop/                        # Tauri 2 桌面端与 Android 工程
    ├── package.json
    └── src-tauri/
        ├── Cargo.toml              # 全平台链接 reader3-server
        ├── tauri.conf.json
        ├── capabilities/default.json
        ├── src/
        │   ├── main.rs / lib.rs
        │   ├── app_desktop.rs      # 桌面端：源码目录拉起或无源码时 spawn_embedded、摸鱼小窗、Alt+M、托盘
        │   └── app_mobile.rs       # Android：应用私有目录内嵌 spawn_embedded
        └── gen/android/            # Tauri Android Gradle 工程（已配置 usesCleartextTraffic = true）
```

---

## 3. 软件系统设计（SDD）

### 3.1 数据持久化规范（无数据库）
- **书籍目录**：`data/<10位随机id>/`（均在 `.gitignore` 中，不入库）：
  - `manifest.json`：书籍元数据、spine 章节索引、嵌套 TOC 树、图片映射。
  - `meta.json`：书库卡片轻量缓存（避免首页扫描全部 manifest）。
  - `chapters/NNNN.html`：按 spine 顺序拆分的正文 HTML（`reader.html` 直接 `{{ current_chapter.content | safe }}` 渲染，安全性由导入阶段清洗保证）。
  - `companion.<卷序号>.json`：按顶层 TOC 分卷存储的人物、别名、关系、时间线与 `analyzed_through` 进度。
- **运行时配置与书源**（均在 `.gitignore`）：
  - `reader3_settings.json`：AI API Key / Model / Base URL。
  - `reader3_sources/`：`sources.json`、`lists.json`、`favorites.json`。
  - `reader3_zlibrary.json`：Z-Library 站点与 Cookie 配置。

### 3.2 多格式导入管线 (`import.rs`)
- **EPUB**（≤ 200 MB）：解压校验 → 提取元数据与图片到 `images/` → 解析 NCX/Nav TOC → 清洗 HTML 写入 `chapters/`。
- **TXT**（≤ 50 MB）：自动编码评分识别 → 提取书名/作者 → 正则识别卷/章标题（无标题按约 15,000 字切分）。
- **PDF**（≤ 200 MB）：`pdf_import::process_pdf` 使用纯 Rust `pdf-extract` 提取文本（`catch_unwind` 防损坏崩溃；无文字层则提示不支持纯扫描件），随后复用 `txt_import::process_txt` 分章，使桌面、Web 与 Android 端行为完全一致。

### 3.3 前端设计系统与响应式策略
- **全局视觉语言**：
  - 统一采用 **纯白/浅灰（`#ffffff` / `#f7f8fa` / `#f3f5f8`）+ 深炭黑文字（`#1a1d24`）+ 现代蓝主色（`#2484ff`）**。
  - 默认书封采用 `book.rs` 中 `COVER_PALETTES` 的 8 组低饱和“书衣”渐变配合纯 CSS 精装内框与书脊高光；`/logo.png` 通过 `lib.rs` 内嵌路由全站提供。
  - **新增界面与组件风格一致性规范**：
    - 新增弹窗、面板、表单控件、按钮及卡片必须**严格沿用原页面与全局设计系统**（复用已有 CSS 变量如 `--bg-card` / `--bg-subtle` / `--border-light` / `--accent` / `--radius-ctl` 与既有按钮类 `.primary` / `.back` / `.danger`，保持字号、圆角、间距和配色与原界面一致，禁止出现突兀的原生黑框或孤立样式）。
    - 弹窗/抽屉右上角的纯图标关闭按钮（`✕`）必须显式重置 `padding: 0`、`min-height` 与 `line-height: 1`，配合 `display: inline-flex; align-items: center; justify-content: center`、圆形/圆角 `var(--bg-subtle)` 背景与 hover 高亮，避免被全局 `button` 的内边距撑偏。
    - 下拉框（`<select>`）应使用圆角定制菜单（或统一自定义组件），避免系统原生黑框弹窗破坏页面一致性。
- **书库页 (`library.html`)**：
  - 桌面端：单行顶栏 + 卡片网格（带排序、`Ctrl+K` 搜索、单本 `⋯` 菜单与批量管理）。
  - 手机端（`≤ 720px`）：微信读书风格——胶囊搜索框内嵌 `书源` 快捷入口、3 列无边框封面流、末位固定 `＋` 导入格（`order: 9999`）、底部 3-Tab 导航栏及原生感底部 Action Sheet。
- **阅读器 (`reader.html`)**：
  - **四套阅读主题**：`day`（日间纯白）、`sepia`（暖羊皮纸 `#F5EFE2`）、`green`（豆沙护眼绿 `#E7F1E8`）、`night`（暗夜 `#16181D` + `color-scheme: dark`）。关系图 SVG 节点与胶囊均使用主题 CSS 变量自适应。
  - **双翻页模式**（`data-page-mode="scroll" | "page"`）：
    - `scroll`：标准纵向滚动。
    - `page`：CSS 多栏横向分页（`column-width` + `translateX`），支持左 30% / 中 40% / 右 30% 点击分区（绑定在 `#main` 含桌面外侧留白）、手机左右滑动、滚轮节流翻页、键盘 `←/→/Space/PageUp/PageDown`，章首/章末自动跨章（带 `?at=end` 落到上一章末页）。
    - 与 `localStorage["reader3-last-position:<book_id>"]` 共享 `ratio` 进度，切换模式或缩放窗口时保持当前阅读位置。
  - **小说模式与人物面板状态解耦**：
    - `body.novel-mode`：控制正文角色高亮与点击弹出 `#char-popup`（持久化于 `reader3-novel-mode`）。
    - `body.panel-open`：独立控制 `#companion-panel` 抽屉/分栏展开；关闭面板仅移除 `panel-open`，不关闭正文高亮。
    - 响应式断点：`900–1180px` 展开面板时自动收起左侧目录；`701–900px` 平板采用分栏对照（`margin-right: 310px`）；`≤ 600px` 手机采用 `100vw` 全宽抽屉与全屏铺满关系图。
    - 人物关系图 (`graphSvg`)：纯 SVG Ego-Graph，支持面板与全屏内滚轮缩放/拖拽；当关联人数 `n ≤ 4` 时自动收紧 `viewBox` 放大展示，且 `n ≤ 3` 时默认显示关系胶囊。
  - **跨页同步**：`/companion`（`companion_admin.html`）增删改角色/关系后通过 `BroadcastChannel("reader3-companion")` 通知阅读页自动重拉数据并重绘高亮。

### 3.4 桌面端与 Android 宿主
- **开箱即用**：`app_desktop.rs` 优先探测源码目录（便于 `tauri dev`）；未探测到时（即 Windows 安装包独立运行），自动使用 `app.path().app_data_dir()` 并调用 `reader3_server::spawn_embedded` 在进程内启动服务。
- **摸鱼模式**：桌面端创建无边框透明置顶 `mini` 窗口（`templates/mini.html`），通过 `start_mini_drag` 轮询鼠标移动实现稳定拖拽，`Alt+M` 全局呼出/隐藏。

### 3.5 发布流水线 (`.github/workflows/release.yml`)
- 推送 `v*` 标签或手动 `workflow_dispatch` 触发：
  - `build-windows`：运行服务端单测 → `pnpm --dir desktop run tauri build` → 产出 NSIS `.exe` 与 `.msi` 安装包。
  - `build-android`：编译全部 4 个 Android ABI（`aarch64` / `armv7` / `x86_64` / `i686`）→ 对齐并签名产出 `MoyuReader-android-universal.apk`。
  - `release`：自动发布 GitHub Release 并挂载 Windows 安装包与 Universal APK。

---

## 4. 关键 `localStorage` 键约定

| Key | 作用域 | 用途 |
| --- | --- | --- |
| `reader3-reading-settings` | 全局 | `{theme, font, line, pageMode}`（首屏 `<head>` 预加载防闪烁） |
| `reader3-novel-mode` | 全局 | `"1"` 表示开启小说模式正文高亮 |
| `reader3-sidebar-collapsed` | 全局 | `"1"` 表示桌面端目录默认折叠 |
| `reader3-mini-settings` | 全局 | 摸鱼模式外观与开关配置 |
| `reader3-library-sort` | 全局 | 书库排序方式（`recent` / `title` / `added`） |
| `reader3-last-position:<id>` | 单书 | `{chapter, ratio, at}` 断点续读与书库进度展示 |
| `reader3-chapters:<id>` | 单书 | `{chapterIndex: maxRatio}` 已读章标记（≥ 98% 打点） |
| `reader3-alias-bindings:<id>` | 单书 | 同名/歧义别名在本章或本卷的角色绑定 |

---

## 5. 开发、测试与排错注意事项

1. **常用命令**：
   - 运行后端测试：`cargo test --manifest-path rust/server/Cargo.toml`
   - 启动 Web 服务：`cargo run --manifest-path rust/server/Cargo.toml`（默认 `http://127.0.0.1:8123`）
   - 检查桌面端编译：`cargo check --manifest-path desktop/src-tauri/Cargo.toml`
   - 启动桌面端开发：`pnpm --dir desktop run tauri dev`
2. **模板热加载注意**：`rust/server` 在启动时加载 `templates/`，修改任意 `.html` 后**必须重启服务**才能生效。
3. **前端样式与风格自检门禁（必做）**：凡涉及 `templates/` 中的 HTML/CSS/交互改动，在提交代码或向用户交付前，必须重启本地服务并在真实浏览器中打开对应页面及弹窗/下拉菜单等动态状态，核验所有新增或修改的界面、按钮、控件是否贴合原有视觉风格（配色、圆角、间距、对齐、无错位/遮挡/报错），确认无误后再交付。
4. **Windows 沙箱注意**：如在受限沙箱环境运行 `cargo test` / `cargo run` 遇到 `link.exe not found` 或 `.git/config` 权限问题，需在具备 MSVC 工具链的环境中执行。
5. **Git 提交身份**：本仓库 `.git/config` 已独立配置提交身份，切勿覆盖用户的全局 `~/.gitconfig`。
6. **Git 提交与推送门禁（必做）**：完成代码或文档改动后，**不要自动执行 `git commit` 或 `git push` 到 GitHub**；仅在用户明确要求提交时执行，或在汇报完成结果时先询问用户是否需要提交。
