# AstrBot Desktop 环境变量清单

更新时间：2026-11-15

主要来源：桌面运行时 Rust 模块（如 `src-tauri/src/backend/config.rs`、`src-tauri/src/update_channel.rs`、`src-tauri/src/bridge/updater_messages.rs`、`src-tauri/src/runtime_paths.rs`、`src-tauri/src/launch_plan.rs`）、资源准备脚本（`scripts/prepare-resources*.mjs`）和发布工作流（`.github/workflows/build-desktop-tauri.yml`）。以下按主要解析/写入阶段分组。

## 1. 桌面运行时直接读取（`src-tauri`）

| 变量 | 用途 | 默认值/行为 |
| --- | --- | --- |
| `ASTRBOT_BACKEND_URL` | 后端基础 URL | 默认 `http://127.0.0.1:6185/` |
| `ASTRBOT_BACKEND_AUTO_START` | 是否自动拉起后端 | 默认 `1`（启用） |
| `ASTRBOT_BACKEND_TIMEOUT_MS` | 后端就绪等待超时 | 开发模式默认 `20000`；打包模式默认回退 `900000` |
| `ASTRBOT_BACKEND_STARTUP_IDLE_TIMEOUT_MS` | 后端启动 heartbeat 空闲超时 | 默认 `60000`，范围 `5000~900000` |
| `ASTRBOT_BACKEND_READY_HTTP_PATH` | 就绪探针 HTTP 路径 | 默认 `/api/stat/start-time` |
| `ASTRBOT_BACKEND_READY_PROBE_TIMEOUT_MS` | 就绪探针单次超时 | 默认回退到 `ASTRBOT_BACKEND_PING_TIMEOUT_MS` |
| `ASTRBOT_BACKEND_READY_POLL_INTERVAL_MS` | 就绪轮询间隔 | 默认 `300`，并按边界 clamp |
| `ASTRBOT_BACKEND_PING_TIMEOUT_MS` | 后端 ping 超时 | 默认 `5000`，范围 `50~30000` |
| `ASTRBOT_BRIDGE_BACKEND_PING_TIMEOUT_MS` | 桥接层 ping 超时 | 默认回退到 `ASTRBOT_BACKEND_PING_TIMEOUT_MS` |
| `ASTRBOT_BACKEND_CMD` | 后端启动命令覆盖 | 未设置则按 launch plan 推导 |
| `ASTRBOT_BACKEND_CWD` | 后端工作目录覆盖 | 未设置则按 launch plan 推导 |
| `ASTRBOT_WEBUI_DIR` | 自定义/开发启动时的 WebUI 目录覆盖 | 打包版忽略该变量，以保证 Core 与 WebUI 来自同一已校验资源包 |
| `ASTRBOT_ROOT` | AstrBot 根目录 | 未设置则按打包/临时目录回退 |
| `ASTRBOT_DASHBOARD_HOST` | 后端读取的 dashboard host 变量 | 若 `DASHBOARD_HOST` 与本变量都未设置，打包态桌面默认写入 `DASHBOARD_HOST=127.0.0.1` |
| `ASTRBOT_DASHBOARD_PORT` | 后端读取的 dashboard port 变量 | 若 `DASHBOARD_PORT` 与本变量都未设置，打包态桌面默认写入 `DASHBOARD_PORT=6185` |
| `ASTRBOT_DESKTOP_EXTRA_PATH` | 启动后端时追加 PATH | 未设置则不追加 |
| `ASTRBOT_DESKTOP_LOCALE` | 托盘/壳层文案语言 | 默认 `zh-CN` |
| `ASTRBOT_DESKTOP_LOG_PATH` | 桌面日志文件路径覆盖 | 未设置则回退到 `ASTRBOT_ROOT/logs/desktop.log` 或临时目录 |
| `ASTRBOT_DESKTOP_MANUAL_DOWNLOAD_URL` | manual-download reason 文案里的下载地址 | 默认 `https://github.com/AstrBotDevs/AstrBot-desktop/releases/latest` |
| `ASTRBOT_DESKTOP_STARTUP_MODE` | 启动画面模式提示 | 未设置则自动判定 `loading/panel-update` |
| `ASTRBOT_DESKTOP_UPDATER_STABLE_ENDPOINT` | stable 通道 manifest URL 覆盖 | 未设置则读 `plugins.updater.channelEndpoints.stable`，再回退 `plugins.updater.endpoints[0]` |
| `ASTRBOT_DESKTOP_UPDATER_NIGHTLY_ENDPOINT` | nightly 通道 manifest URL 覆盖 | 未设置则读 `plugins.updater.channelEndpoints.nightly` |

### 外部后端与托管后端的地址

`ASTRBOT_BACKEND_URL` 设置桌面端连接的地址，不会改变后端子进程实际使用的 dashboard host/port；后者由 `DASHBOARD_HOST` / `ASTRBOT_DASHBOARD_HOST`、对应端口变量及 `cmd_config.json` 决定。由桌面端托管后端时，这两组配置应指向同一个后端监听端点。

如果只需连接独立运行的本机或远端后端，请同时设置 `ASTRBOT_BACKEND_URL` 和 `ASTRBOT_BACKEND_AUTO_START=0`。首次连接时，地址可达就使用已有服务；地址不可达则报告错误，不自动创建替代后端。非托管后端通过后端 API 重启；重启超时后，桌面端不会自动启动一个托管进程来替代它。

托管进程停止后的重启及 Windows 更新准备，会检查配置地址是否仍有 TCP listener。非回环地址可能是本机局域网地址或指向本机的域名，因此不会仅因地址不是 `localhost` 就跳过检查。如果配置地址指向独立远端服务或持续监听的反向代理，TCP listener 仍存在时会保守拒绝替代启动；该检查无法判断代理后的旧进程是否已经退出。

## 2. 源码与资源准备（开发态运行时 / `prepare-resources` / backend build）

| 变量 | 用途 | 默认值/行为 |
| --- | --- | --- |
| `ASTRBOT_SOURCE_DIR` | 源码目录覆盖 | 运行时未设置则自动探测；脚本未设置则用 `vendor/AstrBot` |
| `ASTRBOT_SOURCE_GIT_URL` | 资源准备时源仓库 URL | 默认 `https://github.com/AstrBotDevs/AstrBot.git` |
| `ASTRBOT_SOURCE_GIT_REF` | 资源准备时源仓库 ref | 默认空（不强制切 ref） |
| `ASTRBOT_SOURCE_GIT_REF_IS_COMMIT` | 将 ref 明确标记为 commit | 默认关闭 |
| `ASTRBOT_SOURCE_FORCE_CHECKOUT` | 强制 `git checkout -f` 覆盖本地改动（CI 默认启用） | 默认关闭 |
| `ASTRBOT_DESKTOP_VERSION` | 桌面版本号覆盖 | 默认读取源码 `pyproject.toml` |
| `ASTRBOT_DESKTOP_RELEASE_BASE_URL` | dashboard release 跳转基地址 | 默认 `https://github.com/AstrBotDevs/AstrBot-desktop/releases` |
| `ASTRBOT_DESKTOP_STRICT_BRIDGE_EXPECTATIONS` | bridge 产物校验严格模式 | 默认关闭 |
| `ASTRBOT_PBS_RELEASE` | python-build-standalone release | 默认 `20260211` |
| `ASTRBOT_PBS_VERSION` | python-build-standalone Python 版本 | 默认 `3.12.12` |
| `ASTRBOT_DESKTOP_BACKEND_RUNTIME` | 外部后端 runtime 根目录 | 存在时优先使用 |
| `ASTRBOT_DESKTOP_CPYTHON_HOME` | 外部 CPython 根目录 | 作为 bundled runtime 回退 |
| `ASTRBOT_DESKTOP_TARGET_ARCH` | 显式指定资源准备阶段要打包的桌面目标架构 | 默认空；未设置时回退到当前 Node 进程架构，CI 建议显式传 `amd64` 或 `arm64` |
| `ASTRBOT_DESKTOP_WINDOWS_ARM_BACKEND_ARCH` | Windows ARM64 构建时覆盖 bundled backend Python 架构 | 默认空；在 Windows ARM64 上默认为 `amd64`，可显式设为 `amd64`/`x64` 或 `arm64`/`aarch64` |

## 3. 桌面进程写入给后端子进程

| 变量 | 用途 | 默认值/行为 |
| --- | --- | --- |
| `ASTRBOT_DESKTOP_CLIENT` | 标记桌面客户端环境 | 打包态启动后端时写入 `1` |
| `ASTRBOT_DESKTOP_MANAGED` | 标记后端由桌面进程托管 | 桌面端启动后端时写入 `1`（包括开发态与打包态）；桌面免密会话必须同时具备此标记 |
| `ASTRBOT_DESKTOP_PLUGIN_UI_EXTENSIONS` | 标记 Desktop 支持逐个授权的插件界面扩展 | 桌面端启动托管后端时写入 `1`（包括开发态与打包态）；插件应据此检测能力，协议见 `docs/plugin-ui-extensions.md` |
| `ASTRBOT_DESKTOP_SESSION_SECRET` | 桌面原生层与托管后端之间的内部会话密钥 | 每次桌面进程启动时随机生成 256 位值，仅通过子进程环境和本机回环请求传递，不落盘且不应由用户设置 |
| `ASTRBOT_INSTALLATION_SOURCE` | 标记 AstrBot 匿名指标中的安装来源 | 打包态启动后端时写入 `desktop` |
| `ASTRBOT_BACKEND_STARTUP_HEARTBEAT_PATH` | 桌面端写给后端启动器的 heartbeat 文件路径 | 打包态默认写到 `ASTRBOT_ROOT/data/backend-startup-heartbeat.json` |
| `ASTRBOT_BACKEND_SHUTDOWN_EVENT` | Windows 桌面端写给打包后端启动器的会话内命名 Win32 Event 名称 | 每次在 Windows 打包态启动后端时随机生成 `Local\AstrBotDesktopShutdown-<nonce>`，用于触发后端优雅退出，启动器读取后会从子进程环境中移除 |

### Windows 内置后端的 SSL 密钥日志隔离

Windows 打包模式启动内置 Python 后端时，会从后端子进程环境中移除继承的 `SSLKEYLOGFILE`。部分 Windows Python/OpenSSL 打包运行时在设置该变量后创建 SSL context 时可能退出；移除它会关闭该内置后端的 TLS 密钥日志功能。

此处理只影响 Windows 内置后端子进程，不修改用户或系统的环境变量，也不清理自定义后端命令、Linux 或 macOS 后端的 `SSLKEYLOGFILE`。检测到继承值时，桌面日志会记录 `clearing inherited SSLKEYLOGFILE for packaged backend runtime`，只记录变量名，不记录变量值或密钥日志路径。

如果旧版本的 `backend.log` 出现 `OPENSSL_Uplink(...,08): no OPENSSL_Applink`，且桌面端提示 `Backend process exited before becoming reachable: exit code: 1`，可以检查启动环境中是否设置了 `SSLKEYLOGFILE`。临时排查时，先完全退出已有的 AstrBot Desktop，再从 PowerShell 启动一个不继承该变量的实例；请将示例路径替换为实际安装路径：

```powershell
Remove-Item Env:SSLKEYLOGFILE -ErrorAction SilentlyContinue
& "C:\Path\To\AstrBot.exe"
```

上述命令只修改当前 PowerShell 的进程环境，并影响之后从该终端启动的子进程，无需删除用户或系统环境变量。通过这种方式启动的后端不会使用该变量写入 TLS 密钥日志。

### 局域网访问 WebUI

桌面端默认写入 `DASHBOARD_HOST=127.0.0.1`，因此 WebUI 默认仅允许本机访问。如果需要从同一局域网内的其他设备访问，推荐编辑 AstrBot 命令配置：

```text
~/.astrbot/data/cmd_config.json
```

Windows 对应路径通常为 `C:\Users\<用户名>\.astrbot\data\cmd_config.json`。

```json
{
  "dashboard": {
    "host": "0.0.0.0",
    "port": 6185
  }
}
```

设置后需要完全退出并重新启动 AstrBot Desktop，再通过 `http://<主机内网 IP>:6185/` 访问。开启前请确认系统防火墙允许端口 `6185`，并避免在不可信网络或公网环境暴露该端口。如需恢复默认本机访问，可将 `dashboard.host` 设回 `127.0.0.1` 后重启应用。

环境变量优先级高于 `cmd_config.json`。如果同时设置了 `ASTRBOT_DASHBOARD_HOST` / `DASHBOARD_HOST` 或 `ASTRBOT_DASHBOARD_PORT` / `DASHBOARD_PORT`，桌面端会优先保留环境变量值。

## 4. 发布/CI（GitHub Actions）

| 变量 | 用途 | 默认值/行为 |
| --- | --- | --- |
| `ASTRBOT_DESKTOP_UPDATER_PUBLIC_KEY` | updater 公钥透传到构建步骤 | 默认空；当前由 `.github/workflows/build-desktop-tauri.yml` 传递，Rust 运行时不直接解析 |
| `ASTRBOT_DESKTOP_TARGET_ARCH` | 透传矩阵目标架构给资源准备脚本 | 默认空；Windows workflow 当前会传 `matrix.arch`，避免在 WOA 上误用仿真层 Node 的 `process.arch` |
| `ASTRBOT_DESKTOP_WINDOWS_ARM_BACKEND_ARCH` | 透传 Windows ARM64 backend runtime 架构覆盖配置到构建步骤 | 默认空；具体取值与默认行为见第 2 节 |
| `R2_ACCOUNT_ID` | Cloudflare 账户 ID，用于拼接 R2 S3 endpoint | GitHub Actions repository variable；发布 stable（`tag-poll`）时必填；nightly 不使用 R2 |
| `R2_BUCKET` | Desktop 发布对象所在的 R2 bucket | GitHub Actions repository variable；默认 `astrbot-desktop-releases` |
| `R2_PUBLIC_BASE_URL` | manifest 和 updater 产物的公网基地址 | GitHub Actions repository variable；默认 `https://releases.astrbot.app` |
| `R2_ACCESS_KEY_ID` | R2 S3 API Access Key ID | GitHub Actions repository secret；仅授予发布 bucket 的 Object Read & Write |
| `R2_SECRET_ACCESS_KEY` | R2 S3 API Secret Access Key | GitHub Actions repository secret；禁止写入仓库、日志或构建产物 |

R2 仅用于 stable 发布；nightly 的更新清单与更新包使用 GitHub Releases。R2 发布目录约定：

```text
desktop/releases/<version>/<github-run-id>-<run-attempt>/<artifact>
desktop/releases/<version>/<github-run-id>-<run-attempt>/latest-<channel>.json
desktop/channels/<channel>/latest.json
```

`desktop/releases/` 下只保存原生 updater 使用的安装包、签名与版本 manifest，对象不可变并使用长期缓存；每次 workflow attempt 使用独立目录，安全支持失败重试。`desktop/channels/` 下仅保留通道指针并使用 `no-store`。CI 先上传并校验不可变对象，再发布 GitHub Release，最后替换通道 manifest，避免客户端观察到尚未上传完整的版本。

## 5. 维护约定

- 新增 `ASTRBOT_*` 变量时，必须同步更新本文件与对应模块注释。
- 变量解析与边界逻辑建议集中在 `src-tauri/src/backend/config.rs`、`src-tauri/src/update_channel.rs`、`src-tauri/src/bridge/updater_messages.rs` 或 `scripts/prepare-resources/*` 子模块，避免散落在入口文件。
