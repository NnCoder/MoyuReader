<div align="center">
  <img src="desktop/src-tauri/icons/128x128.png" width="96" height="96" alt="墨鱼阅读 Logo" />
  <h1>墨鱼阅读 (MoyuReader)</h1>
  <p>
    一款轻量级自托管电子书阅读器，基于 <strong>Rust + Axum</strong> 与 <strong>Tauri 2</strong> 构建。<br />
    支持 <strong>EPUB / TXT / PDF</strong> 导入、微信读书风格移动端书架、AI 人物关系梳理与桌面端摸鱼模式。
  </p>

  <p>
    <img src="https://img.shields.io/badge/Rust-Axum-000000?style=flat-square&logo=rust" alt="Rust Axum" />
    <img src="https://img.shields.io/badge/Desktop%20%26%20Mobile-Tauri%202-24C8DB?style=flat-square&logo=tauri&logoColor=white" alt="Tauri 2" />
    <img src="https://img.shields.io/badge/Formats-EPUB%20%7C%20TXT%20%7C%20PDF-2484FF?style=flat-square" alt="Formats" />
    <img src="https://img.shields.io/badge/License-MIT-green?style=flat-square" alt="MIT License" />
  </p>

  <p>
    <a href="#效果演示">效果演示</a> •
    <a href="#核心特性">核心特性</a> •
    <a href="#快速开始">快速开始</a> •
    <a href="#项目结构">项目结构</a> •
    <a href="#配置与数据说明">配置说明</a> •
    <a href="#致谢与协议">致谢与协议</a>
  </p>
</div>

---

## 效果演示

### 1. 书库管理与多格式导入
精装文库式默认封面、实时搜索排序、单本管理菜单及 `.epub` / `.txt` / `.pdf` 拖拽上传：

<p align="center">
  <img src="docs/images/demo-library.gif" width="840" alt="书库管理与导入" />
</p>

### 2. 沉浸阅读与四套阅读主题
支持**日间 / 纸张 / 护眼 / 夜间**四套主题、字号行距调节与底部快速翻页栏：

<p align="center">
  <img src="docs/images/demo-reader-themes.gif" width="840" alt="阅读器与主题切换" />
</p>

### 3. 小说模式：AI 伴读、人物关系图与时间线
开启「小说模式」后自动高亮正文角色名；点击人名弹出关系小图，右侧面板支持**滚轮缩放 / 拖拽平移**、按阅读进度防剧透的角色时间线及全屏关系图：

<p align="center">
  <img src="docs/images/demo-novel-mode.gif" width="840" alt="小说模式与人物关系梳理" />
</p>

### 4. 移动端适配（微信读书风格书架 + 单手伴读）
手机端采用 3 列无边框封面书架、底部导航栏与全宽人物面板，支持拇指区快捷开关小说模式：

<p align="center">
  <img src="docs/images/demo-mobile.gif" width="360" alt="移动端书架与阅读演示" />
</p>

### 5. 桌面端摸鱼模式（Tauri 2）
全局快捷键 `Alt+M` 一键呼出无边框透明置顶单句悬浮条，支持悬停滚轮翻句、自由拖拽定位及进度无缝接力：

<p align="center">
  <img src="docs/images/demo-mini-mode.gif" width="840" alt="桌面端摸鱼模式" />
</p>

---

## 核心特性

- **多格式本地解析**：原生支持 `.epub`（上限 200 MB）、`.txt`（自动识别 UTF-8 / GB18030 / BIG5 / UTF-16，上限 50 MB）与 `.pdf`（纯 Rust 文本提取，上限 200 MB）。
- **全端统一体验**：桌面端与移动端统一采用现代极简设计；桌面/平板/手机自适应布局，支持书库自定义封面、重命名、批量删除与排序。
- **AI 伴读与人物关系梳理**：
  - 按卷隔离存储角色、别名、关系与时间线事件，默认防剧透隐藏后文内容；
  - 人物较少时自动收紧画布放大并直接显示关系标签，支持滚轮缩放、拖拽平移与节点跳转；
  - 支持 DeepSeek 等 OpenAI 兼容接口自动增量分析，也可在无 Key 时通过 `/companion` 手动维护并实时同步。
- **远程书源（`/sources`）**：兼容导入 Legado（阅读）书源 JSON，支持多源并行搜索、收藏与异步下载入库。
- **轻量桌面壳与 Android 端（Tauri 2）**：桌面端支持单句透明置顶悬浮条（摸鱼模式）；Android 端内嵌 Rust 服务运行于本地私有目录。

---

## 快速开始

### 环境要求

- [Rust](https://www.rust-lang.org/)（1.75+ / Cargo）
- 如需运行或构建 Tauri 桌面端：[Node.js](https://nodejs.org/) + [pnpm](https://pnpm.io/)

### 1. 启动 Web 服务

```bash
cargo run --manifest-path rust/server/Cargo.toml
```

启动后在浏览器访问 `http://127.0.0.1:8123`（可通过 `READER3_PORT` 环境变量修改端口）。

### 2. 命令行离线导入书籍

```bash
cargo run --manifest-path rust/server/Cargo.toml -- <book.epub|book.txt|book.pdf>
```

### 3. 启动 Tauri 2 桌面端（可选）

```bash
pnpm --dir desktop install   # 首次运行需要安装依赖
pnpm --dir desktop run tauri dev
```

### 4. 运行单元测试

```bash
cargo test --manifest-path rust/server/Cargo.toml
```

---

## 项目结构

```text
MoyuReader/
├── rust/server/        # Rust (Axum) 核心服务端与 EPUB/TXT/PDF/书源/伴读引擎
├── templates/          # 服务端渲染页面（书库、阅读器、摸鱼条、设置、书源、人物管理）
├── desktop/            # Tauri 2 桌面端与 Android 壳（含摸鱼悬浮窗与系统托盘）
└── docs/               # 架构设计与 README 演示动图
```

---

## 配置与数据说明

- **书籍存储**：每本书独立保存在 `data/<id>/`（含 `manifest.json`、按章拆分的 `chapters/NNNN.html`、`images/` 及按卷存储的 `companion.<卷序号>.json`），无外部数据库依赖。
- **AI 设置（`/settings`）**：支持在页面中配置 DeepSeek API Key、模型与 Base URL（保存在本地 `reader3_settings.json`，已加入 `.gitignore`），也支持通过环境变量 `DEEPSEEK_API_KEY` / `.env` 配置。
- **远程书源（`/sources`）**：书源、导入记录与收藏分文件存储在 `reader3_sources/`。

---

## 致谢与协议

- 本项目最初受 [karpathy/reader3](https://github.com/karpathy/reader3) 启发，在此基础上重写为 Rust 服务端并扩展了现代双端 UI、PDF 解析、AI 人物关系梳理、远程书源及 Tauri 2 桌面/摸鱼模式。
- 开源协议：[MIT License](LICENSE)（仅供个人学习与阅读使用，请遵守所在地区的版权规范及书源站点条款）。
