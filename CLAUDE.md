# Echo

Windows 上的数字生活日记。Slogan：**你和 Windows 的每一天，都值得被记住。**

## 从哪里开始

1. 先读 [docs/ROADMAP.md](docs/ROADMAP.md)，按优先级继续未完成的任务。对照 [docs/TESTING.md](docs/TESTING.md) 验收，性能数据记录在 [docs/perf.md](docs/perf.md)；只有实际验证通过的任务才勾选。
2. 需求看 [docs/PRODUCT.md](docs/PRODUCT.md)，技术方案看 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)，界面看 [docs/DESIGN.md](docs/DESIGN.md)，吉祥物看 [design/mascot/BRIEF.md](design/mascot/BRIEF.md)。

## 关键决策（已确认，不要推翻）

- **只用原生 Rust，不用 Tauri / WebView / Electron**。界面用 Slint；后台 daemon 直接调 Win32（`windows-sys`），不引入 tokio。
- 只支持 Windows（Win10 1903+）。
- 极致轻量：daemon 常驻内存 < 8 MB；界面是独立进程，按需启动，关闭即退出。
- 隐私：按键只计数，不记录内容和顺序；数据默认只存本地。联网仅用于可关闭的检查更新（只请求 GitHub Releases），以及用户在「设置 → 多端同步」主动选择的登录、预览和同步操作。
- **必须安装使用**（Inno Setup，按用户安装），不做免安装版。
- **UI 完全自绘**，不走 Windows 原生视觉（不用 Fluent / Mica），但窗口行为遵循 Windows 习惯。风格是**现代、精致、温暖、克制的俏皮**：界面要像一款高质量的现代桌面软件，温暖只来自暖色调、波波和文案。
  - 两条红线：不要「AI 味」（蓝紫渐变、玻璃拟态、发光），也不要「山寨味」（手绘描边、涂鸦、卡通字体）。
  - **没有 UI 参考图，也不需要**。DESIGN.md 规定的是原则、红线和 token；页面布局和细节由你发挥最好的前端设计能力去做。
- 侧边栏从上到下：主页 / 屏幕使用 / 键盘统计 / 手柄统计（可在「设置 → 记录 → 手柄统计」设为自动 / 始终开启 / 关闭，默认自动按历史记录或连接状态显隐）/ 通知管理，底部用分割线隔开放设置。
- **强调色可以在设置里更换；波波的颜色固定为杏橘 `#FF8A4C`**，不随主题变化。

## 常用命令

```bash
cargo build                                        # 调试构建
cargo build --release                              # 发布构建 → target/release/EchoDaemon.exe、Echo.exe
cargo test -p echo-core                            # 只跑纯逻辑单测
powershell -NoProfile -File scripts/check.ps1      # 提交前必跑：fmt --check → clippy -D warnings → test
powershell -NoProfile -File scripts/package.ps1    # 打包 → dist/Echo-Setup-<版本>.exe（需 Inno Setup 6.3+，见 installer/README.md）
powershell -NoProfile -File scripts/release.ps1 0.2.0 # 改版本号、提交并打标签；git push origin main v0.2.0 后 Actions 自动打包发布
powershell -NoProfile -File scripts/demo.ps1         # 生成 200 天演示数据到 %LOCALAPPDATA%\Echo-demo 并用它启动界面（-NoSeed 只启动）
```

- 依赖版本统一写在根 `Cargo.toml` 的 `[workspace.dependencies]`，各 crate 用 `xxx.workspace = true` 引用，不要在子 crate 里写版本号。
- 工具链是 Rust 1.94：`slint` 固定在 `~1.18`（1.19 需要 Rust 1.95）。SQLCipher 静态链接 OpenSSL，需 MSVC C++ 工具及原生 Windows Perl（如 Strawberry Perl，放在 Git 自带的 Perl 之前）。
- 测试或手动调试时可用环境变量 `ECHO_DATA_DIR` 把数据目录从 `%LOCALAPPDATA%\Echo` 改到别处；设了它，命名管道和单实例 Mutex 名也会带上按目录算的后缀（`paths::instance_name`），可以和正式实例同时运行、互不连通。

## 生成波波插画（codex image_generation）

本机装有 codex CLI，并开启了 `image_generation` 功能。**统一用脚本生成**：

```bash
scripts/gen-image.sh <输出.png> <prompt文件> design/mascot/bobo-reference-sheet.png
```

- **必须**把 `design/mascot/bobo-reference-sheet.png` 作为参考图传进去，保证形象一致；prompt 文件里拼上 `design/prompts/_bobo-character.txt`（标准角色描述）。
- prompt 文件放在 `design/prompts/<名字>.txt`，写英文，只描述画面内容；脚本会自动加上「只生图、不要写文件」的说明。`_` 开头的文件是共享片段。
- App 里用的插画要求**透明背景**（在 prompt 里写 `transparent background`），输出到 `assets/illustrations/`；生成后用 Read 工具检查形象是否一致，不行就重新生成。
- 每张图大约 1–3 分钟，Bash 的 timeout 设成 600000。多张图可以用 `&` 并行启动再 `wait`：脚本按 codex 的会话 id 定位图片，不会拷错。日志在 `design/logs/`（已加入 gitignore）。
- 原理：图片落在 `~/.codex/generated_images/<thread_id>/*.png`，脚本找出后拷进项目。**不要**让 codex 自己拷文件，它沙箱里的 shell 会启动失败（`orchestrator_helper_exit_nonzero`）。
- 生图只用于插画。App 图标、托盘图标这类在小尺寸下要清晰的资源，必须重新绘制成 SVG。

## 目录约定

```
crates/echo-core     数据库与 DPAPI 密钥保护、统计、换算、成就、配置、IPC 协议
crates/echo-sync     多端同步（因果合并文档、可移植快照、10 种存储渠道、快照回滚、DPAPI 凭据、同步服务）
crates/echo-daemon   后台采集 + 托盘 + 提醒（EchoDaemon.exe，windows 子系统）
crates/echo-ui       Slint 界面（Echo.exe）
tools/icon-gen/      独立的图标、插画和安装向导资源生成工具
assets/              运行时资源：fonts / icons / illustrations / tray
design/              吉祥物设定稿、生图 prompt
installer/           Inno Setup 脚本
scripts/             工具脚本
docs/                方案文档
```

## 约定

- 提交信息：`type(scope): 描述`，type 取 feat / fix / refactor / docs / chore / test。
- 代码里不写字面色值，一律使用 `Theme` 里的 token。
- 任何改动都不能记录按键内容或顺序，也不能引入网络请求（可关闭的检查更新和用户主动开启的多端同步除外）。
