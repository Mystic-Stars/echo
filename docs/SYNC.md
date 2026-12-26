# Echo 多端同步

> 交互入口：设置 → 多端同步。核心实现：`crates/echo-sync`、`crates/echo-daemon/src/sync.rs`、`crates/echo-ui/src/pages/sync.rs`。

## 同步什么

| 同步 | 不同步 |
|---|---|
| 每日使用汇总：每台设备每个逻辑日的前台区间、按应用的键鼠计数、小时 × 键码计数、快捷键计数 | 原始分钟明细、应用路径 / 图标、窗口标题、按键内容或顺序 |
| 成就进度与解锁时间 | 记录规则（时区、一天起点、离开判定、排除 / 白名单） |
| 外观（强调色、亮暗主题）、提醒、仪式、免打扰设置 | 自动更新、同步凭据、通知历史、仪式记录、系统事件 |

其他设备的每日汇总写进本机 `sync_focus` / `sync_input` / `sync_key_hour` / `sync_shortcut` 表，
`echo_core::stats` 的查询会自动把本机数据和其他设备的数据合并（时长、应用排行、键鼠计数、键盘热力图、
24 小时分布、快捷键排行和报告 / 图表的汇总）。本机自己的 `day|` 记录只上传，不写 `sync_*`，
所以不会重复计算。本机窗口最近 5 秒的实时增量仍只来自 daemon 的内存数据。

## 支持的存储渠道

界面「存储服务」下拉提供以下 10 种选择，所有渠道都使用同一套因果合并文档和快照校验：

| 渠道 | 传输协议 | 认证 / 凭据 | 写入策略 |
|---|---|---|---|
| WebDAV | HTTPS + 强 ETag / 条件写入 | 用户名 + 密码（Basic） | `echo-sync.json` + 条件写入合并日志 `echo-webdav-state.json` |
| WebDAV 兼容模式 | HTTPS / HTTP 固定文件 | 用户名 + 密码（Basic） | 每台设备自己的 `<actor>.a/b.json` 轮换槽 |
| 阿里云盘 | `api.alipan.com` Open API | 网页登录后的 Token JSON（含 `access_token` / `refresh_token`，自动刷新） | 轮换槽；`createWithFolders` 覆盖上传（秒传或单片 PUT + complete） |
| 夸克网盘 | `open-api-drive.quark.cn` 开放接口 | 默认浏览器完成 Agent 授权后自动获取 Token JSON（`access_token` / `refresh_token` / `device_id`，支持 11001 过期自动刷新并回写） | 轮换槽；先删除同名旧槽，再 `upload_pre` / `update/hash` / `get_upload_urls` / PUT / `upload_finish` 并轮询确认可见 |
| 天翼云盘 | `api.cloud.189.cn` | 包含 `access_token` 的 JSON（H5 登录无 refresh_token，过期后需重新获取） | 轮换槽；上传通道 AES-128-ECB / HMAC-SHA1 / RSA 加密参数，多分片（10 MB）上传后 `opertype=3` 覆盖提交 |
| 中国移动云盘 | 个人云路由接口 | `Authorization: Basic ...`（或包含 `access_token` 的 JSON） | 轮换槽；对请求体签名，SHA-256 校验单分片上传；服务端改名则停止同步 |
| 腾讯微云 | MCP JSON-RPC（`www.weiyun.com/api/v3/mcpserver`） | 默认浏览器完成授权后自动获取 API Key，或手动粘贴 API Key / `MCP_TOKEN=...` 文本 | 轮换槽；先彻底删除旧槽再按 512 KiB 边界 SHA-1 状态哈希分片上传 |
| FTP | WinINet FTP（被动模式、二进制） | 用户名 + 密码 | 轮换槽；`storeFile` 直接覆盖 |
| FTPS | WinINet FTP + TLS（显式 / 隐式） | 用户名 + 密码 | 轮换槽；显式默认端口 21，隐式默认端口 990 |
| SMB | Windows 原生 SMB（`WNetAddConnection2W` + UNC） | 用户名 + 密码 + 可选域 | 轮换槽；共享目录内直接覆盖文件 |

说明：

- 云盘登录统一调用 Windows 默认浏览器，不内置 WebView：
  - 夸克网盘：设置页「使用默认浏览器授权登录」先向夸克官方 Agent 接口申请一次性授权页，再到默认浏览器打开；
    后台每 3 秒轮询 `page_code` / `agent_auth_code`，用户在浏览器确认授权后自动取回 Token JSON、填入凭据并触发预览。
    授权任务 5 分钟超时，等待期间可点击「取消浏览器登录」。
  - 腾讯微云：点击「使用默认浏览器授权登录」后本地生成 16 位授权码并在默认浏览器打开官方授权页；
    后台轮询 `/api/v3/mcp/token/code`，授权成功后自动取回 API Key、填入凭据并触发预览。
  - 阿里云盘：有官方 OAuth 2.0 / 扫码授权，但需要开发者资质审核、创建应用和申请接口权限，不适合内置为免配置入口；
    保留原有手动 Token 流程，「在默认浏览器中登录」打开官方登录页后复制 Token JSON 粘贴即可。
  - 天翼云盘：未找到面向个人的公开 Agent / 设备授权（开放平台面向签约企业），保留原有手动 Token 流程并在默认浏览器打开 H5 登录页。
  - 中国移动云盘：官方 Skill 有 IDaaS 授权，但复用包内登记参数并非公开第三方接入，短票有效期最长约 29 分钟，且 open-ai-space
    不支持删除 / 移动 / 改名 / 覆盖、写范围限定在专属目录，无法满足多端同步的删除与覆盖语义；因此继续使用原有个人云接口，
    保留手动粘贴 Authorization 的流程并在默认浏览器打开网页登录页。
  - 凭据只经 DPAPI 加密保存在本机，仅在点击「保存并启用」后落盘；阿里 / 夸克在同步或预览过程中刷新令牌后会回写新的 Token。
- 云盘 / FTP / SMB 的远程目录由「同步目录」或「服务器地址」指定；`prepare` 会在保存后首次同步时创建
  缺失的同步目录（WebDAV 兼容模式同步阶段不主动 MKCOL，只访问已选目录）。
- 除标准 WebDAV 外，其余 9 种渠道统一走「每设备 `<actor>.a.json` / `b.json` 轮换槽」协议：
  - `SyncSlot` 使用确定性 JSON + SHA-256 校验（`echo.multi-device-sync` v1），单槽上限 32 MB；
  - 每台设备只写自己的槽，交替覆盖 a / b，写入后最多 5 次回读比对，绝不重发写操作；
  - 所有设备的槽都会被读取并合并；目录内最多 128 个槽文件（64 台设备）。

## 因果合并

- 每个记录 key 是一个因果多值寄存器（`SyncDocument` / `SyncVersion`）：每次本地修改生成
  `(actor, counter, wall, seen, value)` 版本；并发修改保留多个前沿版本，可见值取 `(wall, dot)` 最大者。
- 删除是 `value: null` 的墓碑：并发删除优先于新增；观察过删除之后的再次新增会形成新的因果版本并生效。
- 同一设备同一版本号出现不同内容视为设备身份冲突，拒绝合并。
- 快照只包含白名单 key：`cfg|<section>.<field>`、`ach|<id>`、`day|<actor>|<YYYY-MM-DD>`；
  任何未知 key、越界时间、非法计数或超限数据都会被拒绝。
- 标准 WebDAV 模式额外维护公开快照 `echo-sync.json`（20 MB 上限）与私有条件写入合并日志
  `echo-webdav-state.json`（64 MB 上限），包含 `committed` 与中断恢复用的 `pending` proposal；
  已有日志后若任一份文件消失会停止自动重建并报错。

## 同步前快照与回滚

- 每次把云端合并结果应用到本机前，自动保存一份快照到 `<数据目录>\sync\snapshots\<id>.json`，
  最多保留最近 20 份；没有实际改动时自动丢弃，不产生空快照。
- 快照包含 `config.toml` 原文、`achievement` 全表、`sync_*` 同步副本与 `sync://` 虚拟应用行，
  不包含同步凭据、密码或应用原始明细。
- 设置 → 多端同步 →「同步前快照与回滚 → 查看快照」可查看时间与变更摘要，一键确认回滚；
  回滚会恢复上述本机状态，把配置写回 `config.toml`，并触发配置重载与本机新版本同步。
- 回滚时会把合并进来的云端设备日哈希记入 `<数据目录>\sync\rollback_guard.json`，下一次同步
  不会立刻把刚回滚掉的设备日数据写回；云端该日内容再次变化时保护自动失效并重新合并。

## 生命周期

1. 设备首次建立某配置的同步日志时，把本机当前设置 / 成就 / 每日汇总记为初始版本：
   带 `updated_at` 的每日汇总使用记录时间，设置和成就的初始版本 wall 记为 0；
   未修改过的默认设置不参与首次合并，避免新设备的默认值覆盖云端已有设置。
2. daemon 启动时拉起后台同步线程（`echo-daemon/src/sync.rs`）：
   - 每 5 秒读一次 `config.toml`（文件很小）；
   - 自动同步开启时每 120 秒同步一次，失败按 30 / 60 / 120 / 240 / 300 秒退避；
   - 设置页「立即同步」通过命名管道 `Request::SyncNow` 立即触发；
   - 云端合并改写了本机配置时，同步线程给 daemon 窗口发 `WM_APP + 3`，界面线程重新读取 `config.toml`。
3. 设置页「预览合并」和「保存并启用」在界面进程的后台线程调用同一套 `echo_sync::service`：
   - 预览是只读的：读取本机快照 + 云端快照 / 槽，展示本地 / 云端 / 合并后的天数、将更新项数和将移除项数；
   - 保存前会再预览一次，云端版本或本机数据变化时拒绝保存并要求重新预览；
   - 与 daemon 同步共用按数据目录隔离的命名互斥锁 `Local\Echo.Sync<数据目录后缀>`，避免并发写冲突。
4. 同步内容应用到本机：
   - 设置写入 `config.toml`（保留 sync 配置段、记录规则和自动更新等本机字段）；
   - 成就写入 `achievement` 表（进度取较大值，解锁时间取较早的）；
   - 其他设备的 `day|` 重建 `sync_*` 表；删除全部数据会同时清空本机的 `sync_*` 副本，
     本机 `day|` 的缺失会通过因果墓碑传播到其他设备。

## 凭据与配置

- `config.toml` 的 `[sync]` 只保存非敏感字段：`enabled`、`provider`（兼容旧 `mode` 字段）、
  `endpoint`、`directory`、`domain`、`implicit_ftps`、`allow_insecure_tls`、`auto_sync`、`profile`。
  用户名 / 密码 / Token 保存在 `<数据目录>\sync\credentials.bin`，由 Windows DPAPI（当前用户范围 + 固定熵）加密。
- 「跳过 HTTPS 证书验证」只在用户显式开启时，对当前配置的 WebDAV 地址生效；重定向一律不自动跟随，
  避免把 Basic 认证头转发到其他服务。云盘下载 / 上传地址会校验 HTTPS 与允许的域名白名单。
- 同步状态写在 `<数据目录>\sync\status.json`（`phase` / `message` / `last_success` / `updated_at`），
  本机同步日志在 `<数据目录>\sync\state.json`（设备身份、各 profile 的文档、基线、序列号等）。

## 隐私说明

Echo 默认仍然完全离线、无账号、无遥测；只有用户在设置中主动选择存储服务并启用多端同步后，
才会向用户自己选择的 WebDAV / 网盘 / FTP(S) / SMB 服务发起请求。同步内容不包含应用路径、窗口标题、
按键内容或顺序、原始分钟明细；凭据使用 DPAPI 加密并只保存在本机。
