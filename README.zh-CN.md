# hstry

[English](README.md) | 简体中文

把你的 AI 聊天记录汇入一个可全文搜索的 SQLite 数据库。支持导入编程 Agent(Claude Code、Codex、Pi、Cursor、Aider 等)和网页应用(ChatGPT、Claude、Gemini、Perplexity)的对话,提供全文搜索、导出以及跨 Agent 会话恢复。

## 安装

```bash
# Homebrew(macOS 和 Linux)
brew tap byteowlz/tap
brew install hstry

# Arch Linux
yay -S hstry

# Cargo
cargo install --path crates/hstry-cli

# 可选的二进制
cargo install --path .        # 全部二进制(CLI、TUI、MCP、API)
cargo install --path crates/hstry-tui
```

Linux(x86_64/ARM64)和 macOS(Intel/Apple Silicon)的预编译二进制可在 [Releases](https://github.com/byteowlz/hstry/releases) 页面下载。

## 快速上手

```bash
hstry quickstart                      # 扫描已知路径、添加数据源并同步

hstry source add ~/.codex/sessions    # 添加数据源(自动识别适配器)
hstry sync --parallel 2               # 从所有数据源并行导入
hstry import ~/Downloads/chatgpt-export  # 一次性导入

hstry search "how to parse JSON"      # 全文搜索
hstry list --limit 10                 # 最近的对话
hstry show <conversation-id>

hstry resume --search "JSON parser" --agent pi   # 在任意 Agent 中重新打开会话
```

## 命令

| 命令 | 说明 |
|---------|-------------|
| `quickstart` | 扫描已知路径,添加数据源并同步 |
| `sync` | 从所有已配置的数据源并行导入 |
| `import <path>` | 一次性导入,自动识别适配器 |
| `scan` | 检测本机上的聊天记录来源 |
| `search <query>` | 跨消息全文搜索 |
| `find <description>` | 决策模型会话召回("我做 X 的那个会话") |
| `index` | 构建或刷新搜索索引 |
| `list` | 按条件列出对话 |
| `show <id>` / `read` / `peek` | 展示对话内容(分页受限) |
| `remove <id>` | 删除对话及相关数据 |
| `export` | 导出为 markdown/json 或适配器格式 |
| `resume` | 在编程 Agent 中恢复某个会话 |
| `dedup` | 对话去重 |
| `reseed` / `verify` | 从零重建数据源 / 校对数据库与磁盘内容 |
| `source add/list/remove` | 管理导入数据源 |
| `adapters list/add/repo/update` | 管理适配器与适配器仓库 |
| `remote add/test/fetch/sync` | 通过 SSH 同步并搜索远程主机 |
| `web install/login/sync/status` | 基于 Playwright 的网页自动化 |
| `service enable/start/status` | 后台同步服务 + 本地搜索 API |
| `api enable/start/status` | 管理 hstry-api HTTP 接入服务 |
| `config show/path/edit` | 配置管理 |
| `stats` | 数据库统计 |
| `skill install/status/update` | 安装内置的 Agent 检索 skill |
| `mmry extract` | 将记忆导出到 mmry |

适配器安装与 hstry 二进制版本绑定。升级后请运行 `hstry adapters update`;若适配器 manifest 不匹配,sync 将拒绝运行。

## 浏览器扩展

`extension/` 内含 **hstry sync**,这是一个 Chrome MV3 扩展,可把 ChatGPT、Claude、Gemini 和 Perplexity 的对话后台同步到你的本地数据库。它会将新对话 POST 到正在运行的 `hstry-api` 实例(`http://127.0.0.1:41770/ingest`,需 token 认证)。

```bash
hstry api enable   # 在 config 的 [api] 下设置端口/token,然后:
hstry api start    # 将 hstry-api 作为后台进程运行(自管理,不依赖 launchd)
# 或者直接运行:
hstry-api --port 41770   # 可选 --token <secret>
```

在 `chrome://extensions` 中开启开发者模式后加载(Load unpacked,选择 `extension/` 目录)。Provider 开关、端口和 token 均在扩展的选项页中配置。`hstry web` 的 Playwright 命令是扩展的无头替代方案。

## 搜索

查询类型会自动识别:自然语言查询使用 porter 词干化,代码查询则保留下划线、点号和路径分隔符。可用 `--mode natural|code` 强制指定。

常用参数:`--scope local|remote|all`、`--remote <name>`、`--source`、`--workspace`、`--role`、`--no-tools`、`--dedup`、`--json`。

## 找回你记忆中的那个会话

`search` 匹配的是词语。`find` 则接收一段你记忆中的描述,用同一套词法机制提出候选会话,再让决策模型对每个会话卡片与描述的匹配程度打分。结果带有校准后的匹配概率、评分细则强度以及模型挑选出的证据片段。

```bash
hstry find "the session where we worked out why Cortex kills Ghostty when a plist loads"
hstry find "..." --min-probability 0.5 --candidates 20 --json
hstry find "..." --no-decide            # 仅词法基线
```

线上协议为 TypeSafe System One(`POST /v1/systemone`),因此托管式 Jev 与本地 dcsnmkr 引擎(`vllm-sr/d3-lite`、EG2)都只需配置而无需改代码。未配置模型或模型不可达时,`find` 会退回词法排序并明确提示。参见 [docs/decision-recall.md](docs/decision-recall.md)。

```toml
[decision]
enabled = true
endpoint = "http://127.0.0.1:8010"
model = ""                              # 通过 GET /v1/models 自动发现
token = "env:HSTRY_DECISION_TOKEN"
min_probability = 0.2
```

## 会话恢复

`resume` 可在任意受支持的 Agent 中重新打开过去的会话,必要时自动转换格式(Codex 会话可以在 Claude Code 中恢复,反之亦然)。

```bash
hstry resume <conversation-id>
hstry resume --search "async runtime refactor" --agent claude-code
hstry resume --after "2 days ago" --workspace myproject
hstry resume --limit 10                # 浏览并交互式选择
hstry resume --search "the session where ..." --decide   # 按决策模型排序的候选
```

时间过滤接受 ISO 日期、相对日期(`yesterday`、`last week`)和时长(`3 weeks ago`)。默认值来自配置:

```toml
[resume]
default_agent = "pi"

[resume.agents.pi]
format = "pi"
command = "pi --session {session_path}"
session_dir = "~/.pi/agent/sessions"
```

可用占位符:`{session_path}`、`{session_id}`、`{workspace}`。

## 远程同步

通过 SSH 同步并搜索其他机器上的数据库。远程主机需安装 `hstry`。

```bash
hstry remote add laptop user@laptop
hstry remote test laptop
hstry remote fetch --remote laptop
hstry search "auth error" --scope remote --remote laptop
hstry remote sync --remote laptop --direction pull
```

设备命名空间与并发建议参见 [docs/remote-sync.md](docs/remote-sync.md)。

## 服务与 API

`hstry service` 运行一个守护进程,保持搜索索引热更新,并暴露仅限本地的 gRPC 搜索端点;CLI 运行时会优先使用它。`hstry-api` 提供本地 HTTP API(默认 `127.0.0.1:41770`),供外部集成使用,包括浏览器扩展。

环境变量覆盖:`HSTRY_NO_SERVICE=1`、`HSTRY_API_URL`、`HSTRY_NO_API=1`。

## 支持的来源

### 本地 Agent

| 适配器 | 默认路径 |
|---------|--------------|
| `claude-code` | `~/.claude/projects` |
| `codex` | `~/.codex/sessions` |
| `cursor` | Cursor `workspaceStorage`(state.vscdb) |
| `opencode` | `~/.local/share/opencode` |
| `pi` | `~/.pi/agent/sessions` |
| `gemini-cli` | `~/.gemini/tmp` |
| `workbuddy` | `~/.workbuddy/projects` |
| `aider` | 项目目录下的 `.aider.chat.history.md` |
| `goose` | `~/.local/share/goose/sessions` |
| `jan` | `~/jan/threads` |
| `lmstudio` | `~/.cache/lm-studio/conversations` |
| `openwebui` | `~/.open-webui/data` |

### 网页

- **浏览器扩展**(`extension/`):ChatGPT、Claude、Gemini、Perplexity
- **手动导出**:`chatgpt`(Settings > Data controls > Export)、`claude-web`(Settings > Export data)、`gemini`(Google Takeout)

## 适配器

适配器是实现 `detect(path)` 和 `parse(path, options)` 的 TypeScript 模块,通过 Bun/Deno/Node 运行,从 `adapter_paths` 加载。适配器仓库(git、压缩包、本地目录)可用 `hstry adapters repo` 管理。

```bash
hstry adapters repo add-git community https://example.com/adapters.git
hstry adapters update
```

## 配置

遵循 XDG 路径:配置位于 `~/.config/hstry/`,数据位于 `~/.local/share/hstry/`,状态位于 `~/.local/state/hstry/`(可通过 `XDG_*` 覆盖)。默认配置文件为 `~/.config/hstry/config.toml`:

```toml
database = "~/.local/share/hstry/hstry.db"
adapter_paths = ["~/.config/hstry/adapters"]
js_runtime = "auto"  # bun、deno 或 node

[[adapters]]
name = "codex"
enabled = true

[service]
enabled = false
poll_interval_secs = 30

[resume]
default_agent = "pi"
```

全部选项参见 `examples/config.toml`。

## 开发

```bash
just check-all        # 格式化、lint、测试
just update-adapters  # 将适配器复制到 ~/.config/hstry/adapters
```

工作区结构:`hstry-core`(数据库、配置、模型)、`hstry-runtime`(适配器执行)、`hstry-cli`、`hstry-tui`(ratatui)、`hstry-mcp`、`hstry-api`(axum)。发布由 GitHub Actions 自动完成;参见 [docs/RELEASE.md](docs/RELEASE.md) 与 [CHANGELOG.md](CHANGELOG.md)。

## 致谢

灵感来自 Jeffrey Emanuel 的 [cross-agent-session-search (cass)](https://github.com/Dicklesworthstone/coding_agent_session_search)(MIT)。

## 许可证

MIT
