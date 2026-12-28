# reader3 实现思路与复刻指南

> 本文记录 reader3 的**设计思路**和**实现过程**，目标是让后续可以复刻到其它端（手机 App、小程序、桌面端、其它前端框架等）。
>
> 注：当前仓库已把 Python 实现完整迁移到 `rust/server`（`main.rs` 对应原 `server.py`，`epub_import.rs`/`soup.rs` 对应 `reader3.py`，`txt_import.rs`、`store.rs`/`book.rs`、`legacy.rs`、`companion.rs`、`deepseek.rs`、`settings.rs`、`source_*.rs` 同名对应）。下文保留原始设计说明与 Python 名称以便对照算法；实际运行使用 `cargo run --manifest-path rust/server/Cargo.toml`。
>
> 核心结论先放在最前面：**「EPUB 解析 → 结构化 Book 数据」这段算法是平台无关的，可照搬；真正要按端替换的只有「序列化格式」和「服务/UI 层」**。全文围绕这条边界展开。

---

## 1. 核心理念

把一个 EPUB 电子书变成「可以逐章阅读、方便把文字复制给 LLM 一起读」的本地阅读器。

设计上刻意保持简单：

- **离线预处理 + 运行时读取** 两阶段分离：先把 EPUB 一次性解析成结构化数据落盘，运行时只做「读数据 + 渲染」，不重复解析。
- **没有数据库、没有账号、没有增量更新**：一本书 = 一个文件夹（`data/<随机ID>/`），删除文件夹即删除书。
- **内容展示按 spine（物理阅读顺序），导航按 TOC（逻辑目录树）**，这是整个实现里最关键的区分。

---

## 2. 总体架构：三层 + 一条边界

```
┌─────────────────────────────────────────────────────┐
│  Layer 3  服务 / UI 层（平台相关，需重写）              │
│  rust/server/src/main.rs (axum) + templates/*.html   │
├─────────────────────────────────────────────────────┤
│  Layer 2  持久化层（JSON manifest + 分章 HTML）        │
│  manifest.json + chapters/*.html  ←→  StoredBook     │
├─────────────────────────────────────────────────────┤
│  Layer 1  解析层（平台无关，可照搬 / 按语言重写）        │
│  epub_import.rs: process_epub() + 数据结构             │
└─────────────────────────────────────────────────────┘
```

**复刻的关键就是守住 Layer 1 的算法，替换 Layer 2 的序列化格式，重写 Layer 3。**

- Layer 1 的产出物只有两样：一个结构化 `Book` 对象 + 一个 `images/` 目录里的图片文件。
- Layer 2 决定「这个对象怎么存」。当前由 `store.rs` 写成 JSON manifest + 每章一个 HTML 文件，任何语言都能直接读；旧版 `book.pkl` 由 `legacy.rs` 自动读取/迁移。
- Layer 3 决定「怎么展示」。当前是 axum + 服务端模板；换端时按目标平台的 UI 方案重写。

---

## 3. 数据模型（复刻时字段要一一对应）

对应 `book.rs` / `store.rs` 中的结构体（原 Python 版定义在 `reader3.py` 顶部）。四个核心数据类：

| 类 | 含义 | 关键字段 |
|---|---|---|
| `BookMetadata` | 书名/作者/语言等元数据 | `title`, `authors`, `language`, `description`... |
| `ChapterContent` | 一个**物理文件**（spine 项） | `id`, `href`（文件名）, `title`, `content`（HTML）, `text`（纯文本）, `order` |
| `TOCEntry` | 一个**逻辑目录项** | `title`, `href`, `file_href`（文件名）, `anchor`（锚点）, `children`（递归） |
| `Book` | 主对象，被序列化 | `metadata`, `spine`（内容）, `toc`（导航树）, `images`（映射） |

**最容易踩坑的区分：spine vs TOC**

- `spine`：EPUB 里**物理文件**按线性阅读顺序排列的列表。一个 spine 项 = 一个 HTML 文件 = 一「节」（页面上的 Section）。
- `toc`：用户看到的**目录树**，是逻辑导航。一个 TOC 项通过 `href`（可能是 `文件#锚点`）指向某个 spine 文件，甚至指向文件的某一段。

→ **多个 TOC 项可能指向同一个 spine 文件**（例如一本书的目录里「第一章 第一节」「第一章 第二节」其实是同一个 HTML 里的两个锚点）。所以「章节内容」必须按 spine 切，不能按 TOC 切，否则会出现重复或缺失。

复刻时，这两个概念一定要拆开建模，不要合并成一个「章节列表」。

---

## 4. EPUB 处理流水线（复刻的核心算法）

`process_epub()` 是唯一的核心函数，顺序固定，每一步都有它存在的原因：

### 步骤 1：读取 EPUB
用 EPUB 库（Python 用 `ebooklib`）读入。换语言时选该平台对应的 EPUB 解析库，接口不同但语义一致：拿到 `spine`、`toc`、元数据、items（图片/文档等资源）。

### 步骤 2：提取元数据
**必须兼容「单值 / 列表值」两种情况**——EPUB 的 DC 元数据（如 `creator` 作者、`subject` 主题）可能是多个。`extract_metadata_robust()` 用 `get_list` / `get_one` 两个辅助函数分别处理。缺省值给兜底（书名 `"Untitled"`、语言 `"en"`）。

### 步骤 3：提取图片 + 建映射
EPUB 里图片的引用路径很乱（URL 编码、带子目录）。处理三步：

1. 遍历 `ITEM_IMAGE`，把文件名做**白名单清洗**（只保留字母/数字/`._-`），写到 `images/`。
2. 建 `image_map`，**同时用「完整内部路径」和「basename」两种 key** 指向同一个本地相对路径——这是为了兼容 HTML 里五花八门的 `src` 写法。
3. 之后在正文里按映射重写 `<img src>`。

### 步骤 4：解析 TOC
ebooklib 的 TOC 项是**混合结构**：`tuple`（section + 子项）、`Link`、`Section` 三种都要处理（见 `parse_toc_recursive`）。
**兜底**：如果 TOC 为空，从 spine 生成一个扁平列表（`get_fallback_toc`）。

### 步骤 5：按 spine 处理正文（关键）
遍历 `book.spine`（线性顺序），对每个 `ITEM_DOCUMENT`：

1. **修图**：`<img src>` 先 `unquote` 解码，再拿 `basename` 去 `image_map` 查（先全路径、再 basename），命中就改写为本地路径。
2. **清洗 HTML**（`clean_html_content`）：删 `script/style/iframe/video/nav/form/button/input` + HTML 注释。这一步是安全底线——因为后面渲染用了 `| safe` 不过滤输出。
3. **只取 `<body>` 内层 HTML**（`body.contents` 拼接），丢弃 `<head>` 等外壳。
4. **另存一份纯文本**（`extract_plain_text`，空白折叠），专供复制给 LLM / 搜索用。

每个 spine 文件生成一个 `ChapterContent`，`order` 就是它的线性序号。

### 步骤 6：组装 + 序列化
拼成 `Book`，由 `book_store.save_book()` 写成 `manifest.json`（元数据/目录/章节索引）和 `chapters/NNNN.html`（每章正文）。纯文本不再重复存储，读取时按需从 HTML 派生。

**完整对照表（复刻时逐项打勾）：**

- [ ] 按 spine 顺序遍历取内容（不是按 TOC）
- [ ] 元数据兼容单值 / 列表值
- [ ] 图片：清洗文件名 → 双向映射（全路径 + basename）→ 重写 src
- [ ] HTML 清洗：删危险标签 + 注释 + input
- [ ] 只取 body 内层，另存纯文本
- [ ] TOC 兼容 tuple / Link / Section 三种结构 + 空 TOC 回退
- [ ] spine 与 TOC 分开建模

---

## 5. 服务层与导航（复刻时重点看「TOC → spine 映射」）

`server.py` 是读侧的极简实现：

- 书籍存放在项目根的 `data/` 子目录，扫描 `data/<id>/` 下有 `manifest.json`（或旧版 `book.pkl`）的即为一本书。
- 路由：
  - `/` → 图书馆列表
  - `/read/{book_id}` → 重定向到第 0 节
  - `/read/{book_id}/{index}` → 阅读页（index 是 spine 下标）
  - `/read/{book_id}/images/{name}` → 图片文件

**线性翻页**：前后按钮由服务端根据 `index` 算 `prev_idx` / `next_idx`，直接跳 spine 下标，简单可靠。

**目录跳转（TOC → spine 映射）** 是复刻里最需要想清楚的一点，当前实现是放在**客户端 JS** 做的：

- Jinja 渲染时把 `spine` 生成一个 `spineMap`：`{href文件名 → order序号}`。
- 点击目录项时 `findAndGo()` 把 `file_href` 去掉锚点，查 `spineMap` 得到序号，跳转到 `/read/{book_id}/{序号}`。

**为什么这么绕？** 因为服务端模板（Jinja）里难以直接算「这个 TOC 项对应 spine 的第几个」。换到其它端时，这个映射应该**移到服务端或 App 内**：在解析阶段就建好 `{file_href → spine_index}` 的 map（甚至精确到锚点 → 段落位置），随 `Book` 一起存，导航时直接查，比在模板/前端兜圈子更干净。这是复刻时值得改进的点。

---

## 6. 持久化与缓存（当前实现 vs 跨端建议）

**当前**：每本书写成 `manifest.json` + `chapters/NNNN.html`，读侧用 `@lru_cache(maxsize=10)` 缓存书籍对象，并按需加载单章、缓存最近约 16 章，避免每次点击都读整本书。

**跨端复刻建议**：这个格式本身已是语言无关的，其它端可以直接复用：

- `manifest.json` 存元数据、目录树、图片映射和章节索引（`id/href/title/order/file`）。
- `chapters/` 每章一个 HTML 文件；按索引读文件即可，不需要一次性载入全书。
- 图片路径在 JSON 里存相对路径，各端按本地文件 / 静态资源 / 打包资源三种方式加载。
- 纯文本不落盘，由各端按需从 HTML 派生（Python 版见 `book_store._html_to_text()`），节省一份重复存储。

这样一份「结构化数据」产出，可以同时喂给 Web、App、小程序三个端，无需各自再解析 EPUB。

---

## 7. 复刻到其它端的落地路径

### 方案 A：保留 Python 做「预处理」，各端消费 JSON（推荐）
- 保持 `reader3.py` 的解析逻辑不变，继续用 `book_store.save_book()` 输出 manifest + 分章 HTML。
- 各端只写「读 JSON + 渲染」的壳，复用度最高，适合已有 Python 工具链的情况。
- 缺点：端内不能直接导入 `.epub`，需要先在 PC/服务端预处理。

### 方案 B：用目标平台语言重写 Layer 1
- 照着第 4 节的算法清单，用目标平台语言 + 该平台的 EPUB 库重写解析。
- 适合「端内直接打开 .epub」的诉求（如手机 App 本地导入）。
- 关键是**逐项对齐第 4 节的行为**，尤其是「按 spine 取内容」和「图片双向映射」这两处最容易做出 bug。

### 无论哪个方案，UI 层要复刻的交互点
1. 左侧 TOC 树（递归嵌套，当前用 Jinja 宏 `render_toc` 递归渲染）。
2. 中间正文（`{{ content | safe }}` 直接注入清洗后的 HTML）。
3. 底部 Prev/Next 线性翻页 + 「第 N 节 / 共 M 节」。
4. TOC 点击 → 跳对应 spine 下标（见第 5 节的映射逻辑）。
5. 图片相对路径在端内的解析方式要按目标平台适配。

---

## 8. 已知坑与边界情况（复刻时别踩）

- **内容渲染用 `| safe`**：安全完全依赖第 4 步的 `clean_html_content` 清洗，不是输出转义。换端时如果换用富文本组件（如 WebView / RichText），务必保留等价的清洗逻辑。
- **书籍存放在 `data/` 子目录**：服务器必须从项目根目录启动（或用 `READER3_REPO` 指定），否则扫不到书。换端时路径要按平台的文件系统 / 沙盒规则处理。
- **导入每次生成新的随机 ID**：重复导入同一文件会得到第二本书（不会覆盖第一本）。
- **图片文件名清洗**可能造成重名冲突（不同子目录同名文件），当前未处理，极端 EPUB 会覆盖。
- **锚点级定位未实现**：TOC 能定位到「文件」这一级，定位不到「文件内某一段」。复刻时如果要精确锚点跳转，需要在解析阶段记录锚点在 HTML 里的位置。
- **中文 EPUB 编码**：解码用 `utf-8` + `errors='ignore'`，极端情况下非 UTF-8 的书可能丢字符。

---

## 9. 小说模式（AI 伴读）扩展

在基础 reader 之上增加「小说模式」：正文高亮角色名、角色关系图、剧情时间线，区分主角与其它角色，并支持 AI 自动分析或手动维护。

### 数据模型（companion.py）

- `CompanionState`：`volume`/`volume_index`/`volume_start`/`volume_end`（所属卷的标题与 spine 范围）、`analyzed_through`（已「完整」分析到的 spine 下标）、`next_offset`（下一章已分析的字符偏移，用于超长章拆段续传）、`characters[]`、`relationships[]`、`timeline[]`。
- `Volume`：`index`/`title`/`start`/`end`，按顶层 TOC 条目把合集拆成若干卷。
- `Character`：`name`（主键/标准名）、`role`（protagonist / supporting / antagonist / minor，区分主角与其它）、`aliases[]`、`description`。
- `Relationship`：`source` / `target`（用角色标准名，非 id）、`type`、`description`。
- `TimelineEvent`：`character`（角色标准名，不再使用空串的全局剧情事件）、`chapter_index`、`chapter_title`、`event`。

### 关键设计

1. **增量 + 慢追赶**：只把「上次已分析之后」的新章节发给模型；`analyze_step()` 每步最多发送 ~16K 字，小章可合并、超长章按 16K 拆成多段分步发送（`next_offset` 记录拆段进度，避免截断丢内容），步间停顿，由 server 的后台 worker 循环调用，逐步追上用户当前进度。**模型只返回新增或需要修正的条目**（已有且无变化的不重复输出），由 `merge_states()` 在本地合并——否则输出会随全书人物/关系/时间线规模膨胀，最终超过 `max_tokens` 被截断。关系按「当前状态」合并：模型只要再次输出某对角色（不区分 source/target 方向）的关系，就用新关系替换这对角色此前的全部旧关系（如敌人→盟友不会并存）；角色定位也可被后续输出修正（如把着墨较多的配角从 protagonist 改为 supporting），缺省的 role/description 沿用旧值。`deepseek.py` 显式设置 `max_tokens`（默认 8192，可用 `DEEPSEEK_MAX_TOKENS` 覆盖），并把截断的 JSON 解析错误提示为「可能被截断」。
2. **显示门控**：追赶期间（`analyzed_through` 距当前章节 > 1）不展示角色/关系，只显示占位；追上后才输出（`CATCHUP_GAP`）。避免用户中途接入时看到半成品关系图。
3. **AI 与手动共用同一份状态**：每卷一个 `companion.<卷序号>.json`；无 `DEEPSEEK_API_KEY` 时走手动 CRUD，高亮/关系图逻辑完全复用。
4. **高亮在客户端**：DOM TreeWalker 遍历文字节点，按「标准名 + 别名」最长优先正则匹配、包成 `<span class="char-mention" data-char=...>`，不破坏 HTML 标签。换端时要用目标平台的富文本/DOM 等价实现。
5. **关系图用纯 SVG 星形 ego-graph**：当前聚焦角色居中、相关角色环绕、连线标关系类型；主角/反派/配角/次要用不同颜色区分。无第三方图库依赖。图支持拖动平移（pointer 拖拽）与滚轮缩放（`<g transform="translate scale">`）；点某个角色节点即「跳转」到该角色（重新以其为中心）。
6. **章标题来自 TOC**：spine 里的 `title` 是通用的 `Section N`，真正的章名在 TOC；分析时用 `_spine_titles()` 按 `file_href` 建映射（深度优先、后者覆盖前者），让时间线的 `chapter_title` 显示「第一章」而非「Section N」。
7. **关系图跳转 + 后退**：前端维护中心角色历史栈（`graphHistory` / `graphPos`），`setCenter()` 在切换中心时压栈、`jumpTo()` 点节点跳转、`goBack()` 回退到上一个中心角色；面板图和放大浮层各有一个「← 后退」按钮，历史为空（栈底）时禁用。文本点名 / 关系图节点等改变中心的入口统一走 `setCenter()`，保证历史一致。
8. **角色浮窗内嵌关系图**：正文点角色名弹出的浮窗里，除名字/定位/简介外，还内嵌一张小号关系图预览（`graphSvg` 复用），点浮窗图里的节点同样跳转并就地刷新浮窗；浮窗在页面滑动（`scroll` 事件捕获阶段）时自动关闭。
9. **卷（volume）划分**：三部曲等合集按顶层 TOC 拆成多卷（`get_volumes()`：顶层条目的 `file_href` 映射到 spine 下标得到卷边界，前置扉页并入第一卷）。每卷独立分析、独立进度（`analyzed_through` 初始化为 `卷起始-1`），`analyze_step()` 把 target 夹到 `volume_end`，只分析当前卷；读哪卷只展示哪卷的人物/关系/时间线，跨卷人物互不污染。API 通过 `?chapter=N` 定位当前卷。
10. **放大图悬停显示说明**：全屏关系图里，指针悬停在角色节点上时浮出该角色的名字/定位/简介（`showCharTip`，复用 `#char-popup` 的简单模式，`z-index` 提到 400 盖过浮层），移出即隐藏。
11. **角色时间线**：只展示**当前选中角色**的事件（`character` 等于选中角色，忽略历史数据里的全局剧情条目），提示词也要求模型只输出角色事件。没有选中角色时显示引导文案（点击正文高亮的角色名）；顶部吸顶显示当前角色名与定位，点击正文中的其他角色名即可切换。打开或切换角色后，自动滚动到 `chapter_index <= 当前章` 的最后一个章节组并标注「当前」，让时间线直接落在用户读到的位置附近。

### 复刻到其它端的要点

- AI 分析走 DeepSeek（OpenAI 兼容协议），提示词见 `companion.rs` 的 `SYSTEM_PROMPT` / `build_user_prompt`；换任意支持 JSON 输出的 LLM 只需改 `deepseek.rs`。
- 每个卷的 `companion.<卷序号>.json` 是跨端友好的结构化产出，可被 App / 小程序直接消费，无需再解析 EPUB。
- 高亮与关系图是纯前端逻辑，参考 `reader.html` 内脚本即可移植。

## 附：源码对照表

| 逻辑 | 位置 |
|---|---|
| 数据类定义 | `rust/server/src/book.rs`（`BookMetadata` / `TocEntry` / `ChapterInfo` / `Book`）、`store.rs`（`NewBook` / `NewChapter`） |
| 主流程 | `rust/server/src/epub_import.rs: process_epub()` |
| HTML 清洗 | `rust/server/src/soup.rs` / `html.rs` |
| 纯文本提取 | `rust/server/src/text.rs: html_to_text()` |
| TOC 递归解析 | `rust/server/src/epub_import.rs` |
| 空 TOC 回退 | `rust/server/src/epub_import.rs` |
| 元数据健壮提取 | `rust/server/src/epub_import.rs` |
| 序列化 / 读取 | `rust/server/src/store.rs: save_book()` / `book.rs: load_book()` |
| 旧版 book.pkl 迁移 | `rust/server/src/legacy.rs` |
| 目录跳转 JS 映射 | `templates/reader.html` 末尾 `spineMap` + `findAndGo()` |
| 伴读数据模型 | `rust/server/src/companion.rs` 顶部（`CompanionState` / `Volume` / `Character` / `Relationship` / `TimelineEvent`） |
| 卷划分 / 定位 | `rust/server/src/companion.rs: get_volumes()` / `volume_of()` |
| 增量分析一步 | `rust/server/src/companion.rs: analyze_step()` |
| 提示词 | `rust/server/src/companion.rs: SYSTEM_PROMPT` / `build_user_prompt()` |
| DeepSeek 客户端 | `rust/server/src/deepseek.rs` |
| 后台慢追赶 worker | `rust/server/src/main.rs: catchup_worker()` |
| 伴读 API | `rust/server/src/main.rs` 中 `/api/companion/*` |
| 手动 CRUD | `rust/server/src/main.rs` 中 characters / relationships 端点 |
| 前端高亮 / 关系图 / 门控 | `templates/reader.html` 内 IIFE 脚本 |
