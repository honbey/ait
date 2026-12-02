# Ait

> **⚠️ 本项目已归档，不再开发。**
>
> 我已将个人 AI 网关的需求迁移至更成熟的开源项目 [Magpie](https://github.com/yetone/magpie)，
> 其 Web 模式已完整覆盖本项目的代理与用量管理功能。
> 感谢所有关注过本项目的人，仓库保留仅供存档参考。

本项目是为了将不同大模型提供商提供的 API 统一管理，
用户就可以通过一个 `base_url` 和 `api_key` 访问不同提供商提供的各种模型。

主要是代理请求到各提供商的 [OpenAI API](https://developers.openai.com/api/reference/overview) 格式的接口，
在这个过程中记录请求数、Token 用量、访问日志等方便用户审计。

## 特性

- **多提供商支持** — 任何提供 OpenAI Compatible 接口的服务都可接入，已内置 Ollama、llama.cpp、DeepSeek、Zhipu 与通用 OpenAI Compatible 类型
- **Web 管理界面** — 基于 Leptos 0.8 CSR 的 WASM 前端（ECharts 图表）
  - **Admin 管理** — 添加/更新/删除提供商和模型，注意：**Admin API 接口不鉴权**，鉴权完全交由前方反代服务
  - **API Key 管理** — 创建/启用/禁用/删除 API Key
- **日志审计** — 访问日志（含 `X-Request-Id` 全链路追踪）、代理请求日志（含 Token 用量）、敏感操作审计日志，支持自动清理和简单的统计分析；可选把同样的事件以 **JSONL** 镜像到 tracing 输出（`log.jsonl.enabled`），供 Vector 等收集器旁路采集
- **敏感信息检测（DLP）** — 请求体敏感字面量匹配（子串、区分大小写），命中即阻断请求

## 快速开始

### 编译

API - 后端：

```bash
cargo build --release
```

frontend - 前端：

```bash
trunk build --release --cargo-profile release-wasm
```

### 配置

复制配置文件示例并根据需要修改：

```bash
cp config/ait.toml.example config/ait.toml
```

<details>
<summary>默认配置</summary>

```toml
[server]
host = "127.0.0.1"
port = 8000
health_detail = false
health_cache_secs = 30
cache_cleanup_interval_secs = 300
cache_max_entries = 1000
header_read_timeout_secs = 30
graceful_timeout_secs = 10
trusted_proxies = ["127.0.0.1", "::1"]
trusted_proxy_hops = 1

[auth]
enabled = true

[database]
path = "./data/ait.db"
reader_pool_size = 4

[log]
path = "./data/ait-logs.duckdb"
retention_days = 30
flush_interval_secs = 10
flush_batch = 100
channel_cap = 10000
retention_every = 100
analytics_timeout_secs = 10
proxy_log_timeout_secs = 30
analytics_workers = 2
duckdb_memory_limit_mb = 512
duckdb_threads = 2
duckdb_query_timeout_secs = 60
level = "info"
axum = "info"
tower_http_trace = "info"

[log.jsonl]
enabled = false

[proxy]
timeout_secs = 300
connect_timeout_secs = 30
sse_idle_timeout_secs = 60
sse_max_duration_secs = 1800
stream = true
max_response_body_bytes = 8388608
max_request_body_bytes = 8388608
prompt_token_divisor = 3
forward_response_headers = ["retry-after", "x-request-id", "x-ratelimit-*"]

[security]
cors_allowed_origins = []
cors_allow_credentials = false
ssrf_allowed_cidrs = []

[security.dlp]
enabled = false
sensitive_values = []
scan_numbers = false
```

**注意**：所有配置项都可通过环境变量覆盖。变量名格式为 `AIT_<SECTION>__<KEY>`，
**层级之间是双下划线**（单下划线是前缀和路径之间的分隔）：

```bash
export AIT_SERVER__PORT=9000
export AIT_AUTH__ENABLED=true
# 名字里带下划线的键同样可以，双下划线才能区分层级
export AIT_SERVER__CACHE_MAX_ENTRIES=500
# 列表用逗号分隔
export AIT_SECURITY__CORS_ALLOWED_ORIGINS=https://a.example.com,https://b.example.com
```

启动时若存在无法对应到任何配置项的 `AIT_*` 变量，会打印 `warn` 日志 —— 
拼错或沿用旧的单下划线写法（`AIT_SERVER_PORT`）不会静默失效。空值（`AIT_SERVER__PORT=`）
等同未设置。

两个已知限制，遇到时请改用配置文件：

- 列表值里的逗号无法转义，因此 `security.dlp.sensitive_values` 这类值是任意文本的设置，
  内容含逗号时不能用环境变量设置
- 列表只有一个元素、且该元素形如数字或布尔时无法设置：`AIT_SECURITY__DLP__SENSITIVE_VALUES=13800138000`
  会被解析成整数而不是列表。两个及以上元素不受影响

</details>

### 启动

```bash
# 使用默认配置文件 (config/ait.toml)
ait

# 指定配置文件
ait -c /path/to/config.toml
```

## 部署与安全

生产环境下建议在 Ait 前部署 **nginx + Authelia**：

- **`/v1/*`**：不经过 Authelia，由 Ait 自身的 API Key 机制保护。
- **其他路径**（`/`、`/console/*`、`/api/*`）：由 Authelia 强制双因素鉴权。

详细配置见 [docs/auth-proxy.md](docs/auth-proxy.md)。

### 数据库文件即凭据

`database.path` 指向的 SQLite 文件里，上游 provider 的 API Key 是**明文**存储的——代理要用它签名上游请求，无法只存哈希。因此该文件要按密钥来保管：

- 文件权限收紧到只有运行 Ait 的用户可读（WAL 模式下同目录还会出现 `-wal` 与 `-shm` 两个文件，一并处理）；
- 不要提交进版本库，备份要加密；
- 管理接口已不再返回明文 key（`GET /api/providers/{id}/api-key` 自 v0.2.1 起移除），但能读该文件的人等同于拿到全部上游凭证。

日志库同理：`proxy_log` 里记录的是请求元数据与错误信息，不含上游密钥，但会包含模型名、Key 名称、客户端 IP 与延迟。

## Web 管理界面

构建前端后将 `frontend/dist/` 与后端二进制一起部署，启动后通过 `http://{host}:{port}` 访问。

详细说明见 [docs/frontend.md](docs/frontend.md)。

## OpenAI Compatible 接口

认证方式：`Authorization: Bearer <token>` ，
可以通过配置文件 `auth.enabled: false` 关闭认证，注意：关闭后**整个项目内部会完全没鉴权**。

| 方法 | 路径 | 说明 |
| ------ | ------ | ------ |
| POST | /v1/chat/completions | 聊天补全 |
| POST | /v1/completions | 文本补全 |
| POST | /v1/embeddings | 文本嵌入 |
| POST | /v1/responses | 新版接口 |
| GET | /v1/models | 模型列表 |
| GET | /health | 健康检查 |

## 支持的提供商类型

- [x] llama.cpp (llama-server OpenAI Compatible 接口)
- [x] Ollama (OpenAI Compatible 接口)
- [x] DeepSeek
- [x] Zhipu

## 许可证

MIT.
