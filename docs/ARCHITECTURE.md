# Echo 技术架构

> 产品需求见 [PRODUCT.md](PRODUCT.md)，界面规范见 [DESIGN.md](DESIGN.md)，执行顺序见 [ROADMAP.md](ROADMAP.md)。

## 1. 总体：两个进程

```
┌──────────────────────────────┐        ┌───────────────────────────────┐
│ echo-daemon (后台常驻)        │        │ echo-ui (按需启动, 关闭即退出)  │
│                              │        │                               │
│  单线程 Win32 消息循环         │  命名  │  Slint 界面                    │
│  ├─ 隐藏的普通顶层窗口         │ 管道   │  ├─ 主窗口 (完全自绘)            │
│  │   ├─ WM_INPUT  (Raw Input) │◀──────▶│  ├─ 仪式卡片小窗                │
│  │   ├─ WinEvent 前台切换回调  │        │  └─ 报告 PNG 导出               │
│  │   ├─ 会话 / 电源事件         │        │                               │
│  │   └─ 托盘图标消息            │        │  使用 SQLite 读快照 (WAL)       │
│  ├─ SetTimer: 落盘 / 空闲检测 │        └───────────────────────────────┘
│  ├─ 提醒调度 + Toast 通知      │                    │
│  └─ 成就评估                   │                    │
│              │                │                    │
└──────────────┼────────────────┘                    │
               ▼                                     ▼
        %LOCALAPPDATA%\Echo\echo.db  (SQLite, WAL 模式)
```

- **后台不带任何 UI 框架**：托盘、Toast、消息循环都直接调 Win32 / WinRT。
- **没有异步运行时**（不引入 tokio）：所有事件都来自同一个 Win32 消息循环，单线程就够了，内存和二进制体积都最小。
- **内存里累加，定时落盘**：计数先放在内存结构里，每 60 秒（以及锁屏、睡眠、退出时）一次事务写入 SQLite。
- **界面查询以只读为主**：WAL 模式支持一写多读，实时统计把数据库读快照与管道增量合并。UI 在同步排除标记、保存展示规则、维护数据和确认单张庆祝卡时短暂写库。
- **仪式卡片也由 echo-ui 负责**：后台需要展示富内容卡片时，执行 `Echo.exe --card morning`，小窗显示完就退出。后台自己只发简单 Toast。

### 实时统计和数据维护

- 主页和键盘页检查最后输入时间，250 ms 内的变化合并查询。当前屏幕期间和无新输入时约每秒刷新。查询线程只缓存同一只读连接、同一期间、同一 SQLite `data_version` 下的已落盘汇总。每次复制后再并入 `LiveDelta`，并按原始应用 ID 的展示映射聚合。历史期间只在进入、切换时加载，最小化时不做定时查询。
- 别名和成员关系保存在 `meta.app.display.v1`。原始应用表、前台区间、排除判断和额度按原应用保留。展示规则跟随本机数据库，导入时不套用源文件的 ID。
- 导入、删除通过按数据目录区分的维护互斥量协调。后台在线时必须先确认 `BeginMaintenance` 暂停并落盘，操作结束释放锁，`EndMaintenance` 或后台下一次检查恢复原暂停截止时间。后台未运行时持有单实例锁。导出使用独立读事务。维护后丢弃旧查询线程的过期结果，避免重用已失效的应用 ID。
- [第三方导入](IMPORT.md)在预览时读取一次源文件，确认后重新核对记录规则和日期冲突。KeyStats 按源日期补充键鼠汇总，查询时本机记录优先。Tai 应用用时独立展示。两类数据都不生成原生事件，不参与成就和额度提醒。
- 解锁、累计游标和待庆祝列表在同一事务中提交。系统通知只在成功提交后尝试。卡片按 ID 逐张确认，读改写过程持有 SQLite 写锁。

## 2. 界面技术：Slint

不用 WebView，在几个原生 Rust 方案中选 **Slint**：

| 方案 | 结论 |
|---|---|
| **Slint** ✅ | 声明式 `.slint` 语言写界面，内置属性动画和状态切换，适合做精致动效；支持 SVG 和 PNG；渲染器可选（Skia 画质最好，软件渲染器最省内存）；生态成熟，有 Windows 支持。Echo 以 GPL-3.0 发布，Slint 按 GPL-3.0-only 许可使用 |
| egui | 即时模式，开发快，但难以做出精致的品牌感和细腻动效 |
| iced | Elm 架构不错，但 wgpu 带来的内存基线偏高，动画支持弱 |
| gpui | 能力强，但 API 不稳定，对 Zed 之外的项目支持有限 |
| 纯 Direct2D 自绘 | 最轻，但等于自己写一个 UI 框架，不划算 |

**完全自绘，不走 Windows 原生视觉**：不用 Mica、亚克力和系统控件样式。标题栏、窗口按钮、开关、滚动条全部按 [DESIGN.md](DESIGN.md) 自己画。窗口仍然保留系统框架，通过 `WM_NCCALCSIZE` 把整个窗口都变成客户区，这样能保留系统阴影、边缘缩放、Aero Snap 和贴靠布局菜单；圆角通过 `DWMWA_WINDOW_CORNER_PREFERENCE` 设置。

**主题**：所有颜色 token 放在 Slint 的全局 `Theme` 单例里。用户在设置中更换强调色时只改这一处；波波的颜色固定，不受影响。

**字体**：构建时嵌入 `assets/fonts/` 的字体文件。仅当 HarmonyOS Sans SC 的 400 / 500 / 700 三个字重都已注册时使用该家族，否则用 Microsoft YaHei UI。选择系统字体并不自动排除嵌入文件，发布前仍需核对许可，见 [S2](spikes.md)。

**图标**：使用 Lucide 图标（ISC 许可）的 SVG，统一 1.75px 线宽，放在 `assets/icons/`。

**图表**：Slint 没有图表库，自己写几个组件即可：时间色带和柱状图用 `Rectangle`，趋势线用 `Path`，日历热力图和键盘热力图用 `for` 循环生成格子。这几种图表都不复杂，自己写也更容易统一风格。

## 3. Cargo 工作区

```
Echo/
├─ Cargo.toml                 # workspace
├─ crates/
│  ├─ echo-core/src/          # 纯逻辑，无 Win32 依赖，可单元测试
│  │   ├─ db.rs               # schema、迁移、写入、查询
│  │   ├─ import.rs           # Echo JSON 合并、导入前备份和事务
│  │   ├─ migration/          # 第三方解析、差异预览、批次管理和历史查询
│  │   ├─ model.rs            # 数据结构
│  │   ├─ stats.rs            # 聚合查询（日/周/月）
│  │   ├─ convert/            # 「换算」系统
│  │   ├─ achievements/       # 成就定义与评估
│  │   ├─ config.rs           # 用户设置 (TOML)
│  │   └─ ipc.rs              # 命名管道协议定义
│  ├─ echo-daemon/src/        # #![windows_subsystem = "windows"]
│  │   ├─ main.rs             # 消息循环
│  │   ├─ input.rs            # Raw Input
│  │   ├─ foreground.rs       # 前台窗口追踪
│  │   ├─ idle.rs             # 空闲检测
│  │   ├─ tray.rs             # 托盘图标与菜单
│  │   ├─ toast.rs            # Toast
│  │   ├─ scheduler.rs        # 提醒与仪式调度
│  │   └─ pipe.rs             # IPC 服务端
│  └─ echo-ui/
│      ├─ src/main.rs
│      ├─ src/window.rs       # 自绘窗口: NCCALCSIZE / 命中测试 / 圆角
│      └─ ui/
│          ├─ theme.slint     # Theme 全局单例（全部 token）
│          ├─ components/     # 按钮、开关、分段控件、卡片、图表…
│          └─ pages/          # home / screen / keyboard / notifications / settings / report / achievement
├─ tools/icon-gen/            # 图标、插画和安装向导资源工具
├─ assets/
│  ├─ fonts/                  # 构建时嵌入的字体
│  ├─ icons/                  # Lucide SVG
│  ├─ illustrations/          # 波波插画（透明底 PNG @1x/@2x）
│  └─ tray/                   # 托盘图标
├─ design/                    # 吉祥物设定稿与生图 prompt
├─ installer/                 # Inno Setup 脚本与向导插画
├─ scripts/                   # 工具脚本（生图等）
└─ docs/
```

- 可执行文件名：`EchoDaemon.exe`（daemon）、`Echo.exe`（界面，开始菜单快捷方式指向它）。在 Cargo 里用 `[[bin]] name` 指定。
- 数据目录：`%LOCALAPPDATA%\Echo\`（`echo.db`、`config.toml`、`logs\`）。

**依赖（刻意保持精简）**

| crate | 用途 |
|---|---|
| `windows-sys` | daemon 的 Win32 调用（比 `windows` 编译更快、体积更小） |
| `windows` | Toast 和媒体播放状态等 WinRT 接口 |
| `rusqlite` (bundled) | 数据库 |
| `slint` | 界面（仅 echo-ui） |
| `serde` + `toml` | 配置 |
| `time` | 日期计算 |

不引入：tokio、日志框架（自己写约 50 行的滚动文件日志）、chrono。

**发布配置**

```toml
[profile.release]
opt-level = "s"
lto = true
codegen-units = 1
panic = "abort"
strip = true
```

## 4. 数据模型（SQLite）

下方为结构摘要。实际字段约束、索引、版本及升级顺序以 [db.rs 中的迁移](../crates/echo-core/src/db.rs) 为准。

```sql
CREATE TABLE app (
  id           INTEGER PRIMARY KEY,
  exe_path     TEXT NOT NULL UNIQUE,
  exe_name     TEXT NOT NULL,
  display_name TEXT,              -- 从文件版本信息读取 FileDescription
  icon         BLOB,              -- 32px PNG，首次见到时提取
  excluded     INTEGER NOT NULL DEFAULT 0,
  first_seen   INTEGER NOT NULL
);

-- 前台区间（相邻且同一应用的区间会合并）
CREATE TABLE focus_span (
  app_id   INTEGER NOT NULL REFERENCES app(id),
  start_ts INTEGER NOT NULL,      -- unix 秒
  end_ts   INTEGER NOT NULL
);
CREATE INDEX idx_focus_start ON focus_span(start_ts);

-- 活跃/离开区间
CREATE TABLE presence_span (start_ts INTEGER, end_ts INTEGER, state INTEGER);

-- 键鼠：分钟 × 应用
CREATE TABLE input_minute (
  minute_ts INTEGER NOT NULL,
  app_id    INTEGER NOT NULL,
  keys INTEGER, lclick INTEGER, rclick INTEGER, mclick INTEGER,
  scroll INTEGER, mouse_mm INTEGER,
  PRIMARY KEY (minute_ts, app_id)
) WITHOUT ROWID;

-- 键位分布：小时 × 键（无顺序，不可还原输入）
CREATE TABLE key_hour (
  hour_ts INTEGER NOT NULL, vk INTEGER NOT NULL, count INTEGER NOT NULL,
  PRIMARY KEY (hour_ts, vk)
) WITHOUT ROWID;

CREATE TABLE shortcut_day (
  day TEXT NOT NULL, combo TEXT NOT NULL, count INTEGER NOT NULL,
  PRIMARY KEY (day, combo)
) WITHOUT ROWID;

CREATE TABLE sys_event   (ts INTEGER, kind INTEGER);          -- boot/unlock/lock/sleep/wake
CREATE TABLE achievement (id TEXT PRIMARY KEY, progress INTEGER, unlocked_at INTEGER);
CREATE TABLE ritual_log  (day TEXT, kind TEXT, PRIMARY KEY (day, kind)); -- 防止同一天重复触发
CREATE TABLE notification_log (ts INTEGER, kind TEXT, title TEXT, body TEXT); -- 通知历史
CREATE TABLE meta        (key TEXT PRIMARY KEY, value TEXT);  -- schema 版本、安装日期等

-- v3 外部汇总。撤销时按批次级联删除日期和图标，保留本机采集记录。
CREATE TABLE import_batch (id INTEGER PRIMARY KEY, source TEXT, created INTEGER, report TEXT);
CREATE TABLE import_day  (kind TEXT, day TEXT, batch INTEGER REFERENCES import_batch(id) ON DELETE CASCADE,
                          payload TEXT, PRIMARY KEY (kind, day));
CREATE TABLE import_icon (batch INTEGER REFERENCES import_batch(id) ON DELETE CASCADE,
                          app TEXT, png BLOB, PRIMARY KEY (batch, app));
-- v4 多端同步副本（来自其他设备的每日汇总；查询与上面的表 UNION 合并）
CREATE TABLE sync_device  (device TEXT PRIMARY KEY, last_seen INTEGER NOT NULL);
CREATE TABLE sync_day     (device TEXT, day TEXT, hash TEXT, layout TEXT, PRIMARY KEY (device, day));
CREATE TABLE sync_focus   (device TEXT, day TEXT, app_id INTEGER, start_ts INTEGER, end_ts INTEGER);
CREATE TABLE sync_input   (device TEXT, day TEXT, app_id INTEGER, minute_ts INTEGER, keys INTEGER, lclick INTEGER, rclick INTEGER, mclick INTEGER, scroll INTEGER, mouse_mm INTEGER);
CREATE TABLE sync_key_hour(device TEXT, day TEXT, hour_ts INTEGER, vk INTEGER, count INTEGER);
CREATE TABLE sync_shortcut(device TEXT, day TEXT, combo TEXT, count INTEGER);
```

估算：每天几千行，一年下来在 30 MB 以内。超过 90 天的 `input_minute` 可以压缩成小时粒度（可选）。

## 5. 性能预算

| 指标 | 目标 |
|---|---|
| daemon 常驻内存（工作集） | < 8 MB |
| daemon 平均 CPU | < 0.1% |
| daemon 二进制体积 | < 3 MB |
| 每天磁盘写入 | < 2 MB |
| echo-ui 冷启动 | < 400 ms |
| echo-ui 打开时内存 | < 60 MB（关闭后为 0） |

## 6. 安装与系统集成

**Echo 必须安装使用，不提供免安装版。** 安装包用 **Inno Setup** 制作：

| 选型 | 结论 |
|---|---|
| **Inno Setup** ✅ | 生成单个 `.exe` 安装程序；向导页可以换成波波的插画，和品牌风格统一；支持按用户安装（不需要管理员权限）；能直接给开始菜单快捷方式设置 AppUserModelID；脚本简单，生态成熟 |
| WiX (MSI) | 更适合企业部署，但向导界面很难定制，写起来也繁琐 |
| MSIX | 安装和卸载最干净，但必须签名；文件和注册表会被虚拟化，开机自启和后台常驻都要用专门的扩展声明，限制太多 |

安装程序负责：

- 安装到 `%LOCALAPPDATA%\Programs\Echo`（按用户安装，不弹 UAC）；后续可选「为所有用户安装」。
- 创建开始菜单快捷方式，并写入 AUMID `Echo.App`，Toast 通知依赖它。
- 按用户选择注册开机自启（`HKCU\...\Run`），并注册 `echo://` 协议供 Toast 按钮使用。
- 安装完成后启动 daemon，并弹出首次见面的欢迎卡片。
- 卸载时先通过命名管道通知 daemon 退出，再删除程序文件、自启项和 AUMID；询问用户「是否同时删除记录数据」（默认保留）。
- 覆盖安装（升级）时保留数据；数据库 schema 迁移由 daemon 启动时自动完成。

其他系统集成：

- **单实例**：用命名 Mutex。
- **多端同步（可选）**：`crates/echo-sync` 实现因果合并文档（`SyncDocument`）、便携快照（`config` 部分字段 + 成就 + 每台设备每日汇总）、同步前快照与回滚（`snapshots.rs`）、DPAPI 加密凭据与状态文件，以及 10 种存储渠道适配（`providers/`）：WebDAV 标准（公开快照 `echo-sync.json` + 条件写入日志 `echo-webdav-state.json`）、WebDAV 兼容模式，以及阿里云盘、夸克网盘、天翼云盘、中国移动云盘、腾讯微云、FTP、FTPS、SMB（后 9 种统一走每台设备 `<actor>.a/b.json` 轮换槽）。daemon 的后台线程（`echo-daemon/src/sync.rs`）每 120 秒或收到 `Request::SyncNow` 时调用 `echo_sync::service::sync_now`；合并到的其他设备每日汇总写入 `sync_focus` / `sync_input` / `sync_key_hour` / `sync_shortcut`，`echo_core::stats` 查询自动 UNION，本机自己的记录只上传不写入 `sync_*`。设置页「多端同步」分组包含存储服务显示与更改、二级渠道列表的「配置」入口、三级服务商配置弹窗（只读预览 / 保存并启用）、同步状态 / 立即同步 / 停用、自动同步，以及同步前快照与一键回滚；预览 / 同步共用按数据目录隔离的命名互斥锁。详细设计见 [SYNC.md](SYNC.md)。默认不启用，保持离线、无账号、无遥测。
- **更新**：默认的另一项联网功能，可在「设置 → 通用 → 自动更新」关闭。daemon 开机 10 分钟后、之后每 6 小时启动一次 `Echo.exe --update-check`（不开窗口），它按 `update.json` 节流到约一天一次，用 WinHTTP 请求 GitHub `releases/latest`（`echo_core::update`）。发现新版本、允许自动安装、主窗口没打开、且是安装版时：下载 `Echo-Setup-<版本>.exe` 到 `%TEMP%\Echo-update`，按 GitHub 资源的 `digest` 校验 SHA-256，再以 `/VERYSILENT` 运行；同一版本只自动尝试一次。设置页「关于」可手动检查并「立即更新」（`/SILENT /relaunch=1`，装完重新打开界面）。不上传任何记录。
- **发版**：推送 `v*` 标签触发 `.github/workflows/release.yml`：校验标签与 `Cargo.toml` 版本一致 → release 构建 → Inno Setup 打包 → 创建 Release（安装包 + `SHA256SUMS.txt`）→ 重新部署官网。版本号用 `scripts/release.ps1 <版本>` 修改并打标签。
