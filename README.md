# 墨鱼阅读 (Reader3)

一款轻量级自托管电子书阅读器（Rust + Axum 后端，Tauri 2 桌面与 Android 端），支持 **EPUB / TXT / PDF** 导入、微信读书风格移动端书架、**AI 人物关系梳理与时间线伴读（小说模式）**、远程书源以及桌面端**摸鱼模式**。

---

## 效果演示

### 1. 书库管理与多格式导入
精装文库式默认封面、实时搜索排序、单本管理菜单及 `.epub` / `.txt` / `.pdf` 拖拽上传：

![书库管理与导入](docs/images/demo-library.gif)

### 2. 沉浸阅读与四套阅读主题
支持**日间 / 纸张 / 护眼 / 夜间**四套主题、字号行距调节与底部快速翻页栏：

![阅读器与主题切换](docs/images/demo-reader-themes.gif)

### 3. 小说模式：AI 伴读、人物关系图与时间线
开启「小说模式」后自动高亮正文角色名；点击人名弹出关系小图，右侧面板支持**滚轮缩放 / 拖拽平移**、按阅读进度防剧透的角色时间线及全屏关系图：

![小说模式与人物关系梳理](docs/images/demo-novel-mode.gif)

### 4. 移动端适配（微信读书风格书架 + 单手伴读）
手机端采用 3 列无边框封面书架、底部导航栏与全宽人物面板，支持拇指区快捷开关小说模式：

![移动端书架与阅读演示](docs/images/demo-mobile.gif)

### 5. 桌面端摸鱼模式（Tauri 2）
全局快捷键 `Alt+M` 一键呼出无边框透明置顶单句悬浮条，支持悬停滚轮翻句、自由拖拽定位及进度无缝接力：

![桌面端摸鱼模式](docs/images/demo-mini-mode.gif)

---

## 核心功能

- **多格式书籍导入**：支持 `.epub`（上限 200 MB）、`.txt`（自动识别 UTF-8 / GB18030 / BIG5 / UTF-16，上限 50 MB）与 `.pdf`（纯 Rust 文本提取，上限 200 MB）。
- **书库管理**：支持按最近读过 / 名称 / 加入时间排序，支持自定义封面、重命名、批量删除与独立生成的精装渐变书衣。
- **小说模式（AI 伴读 & 手动维护）**：
  - 按卷隔离存储角色、别名、关系与时间线事件，默认防剧透隐藏后文事件；
  - 人物较少时自动收紧视图放大并直接显示关系标签，支持滚轮缩放、拖拽平移与节点跳转；
  - 未配置 DeepSeek API Key 时，也可通过 `/companion` 页面手动增删维护，保存后自动同步到已打开的阅读页。
- **远程书源（`/sources`）**：兼容导入 Legado（阅读）书源 JSON，支持多源并行搜索、收藏与异步下载入库。
- **桌面端与摸鱼模式（Tauri 2）**：可选轻量桌面壳，支持全局快捷键 `Alt+M` 呼出无边框置顶单句悬浮条，悬停滚轮翻句，退出自动回到主阅读器对应位置。

---

## 快速开始

### 1. 启动 Web 服务（默认 `http://127.0.0.1:8123`）

```bash
cargo run --manifest-path rust/server/Cargo.toml
```

### 2. 命令行离线导入书籍

```bash
cargo run --manifest-path rust/server/Cargo.toml -- <book.epub|book.txt|book.pdf>
```

### 3. 启动桌面端（可选，Tauri 2）

```bash
pnpm --dir desktop install   # 首次运行
pnpm --dir desktop run tauri dev
```

### 4. 运行单元测试

```bash
cargo test --manifest-path rust/server/Cargo.toml
```

---

## 配置与数据目录

- **书籍数据**：存储在 `data/<id>/`（含 `manifest.json`、按章拆分的 `chapters/NNNN.html`、`images/` 与按卷存储的 `companion.<卷序号>.json`）。
- **AI 设置（`/settings`）**：支持配置 DeepSeek API Key、模型与 Base URL（保存在 `reader3_settings.json`，也支持 `DEEPSEEK_API_KEY` 等环境变量）。
- **远程书源（`/sources`）**：保存在 `reader3_sources/` 目录。

## License

MIT
