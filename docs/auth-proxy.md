# 部署：nginx + Authelia 鉴权代理

Ait 本身不提供 Web 管理界面的用户/密码/2FA 功能。
生产环境下，建议在 Ait 前部署 **nginx + Authelia**，由 Authelia 负责 Web 管理面的双因素鉴权，
而 `/v1/*` 代理接口仍由 Ait 自身的 API Key 机制保护。

## 架构

```
浏览器 ──► nginx ──┬── /v1/* ──────────────► Ait (API Key 鉴权)
                   ├── /health ────────────► Ait (无鉴权)
                   └── /, /console/*, /api/*
                       │
                       ▼
                   Authelia 2FA ──► Ait (转发 Remote-User header)
```

- `/v1/*` 和 `/health`：**不经过 Authelia**，直接到达 Ait。
- 其他路径（`/`、`/console/*`、`/api/*`）：
nginx 通过 `auth_request` 指令将请求转发给 Authelia 验证，通过后在 `proxy_set_header`
中设置 `Remote-User`，Ait 据此识别管理用户身份（仅用于 overview 页面的问候语，不用于鉴权）。

## nginx 配置示例

```nginx
upstream ait_backend {
    server 127.0.0.1:8000;
}

upstream authelia_backend {
    server 127.0.0.1:9091;
}

server {
    listen 443 ssl http2;
    server_name ait.example.com;

    ssl_certificate     /etc/ssl/certs/ait.example.com.pem;
    ssl_certificate_key /etc/ssl/private/ait.example.com.key;

    # ── /v1/* : 不经过 Authelia，直接转发 ──
    location /v1/ {
        proxy_pass http://ait_backend;
        proxy_set_header Host              $host;
        proxy_set_header X-Real-IP         $remote_addr;
        proxy_set_header X-Forwarded-For   $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;

        # 必须 >= proxy.sse_max_duration_secs（默认 1800）。
        # nginx 默认 60s，不显式配置的话 SSE 回答会在 60s 被掐断，
        # 客户端表现为"流式回答说到一半就没了"且收不到任何错误事件。
        proxy_read_timeout 1800s;
        proxy_buffering off;
    }

    # ── /health : 不经过 Authelia，用于负载均衡/监控探活 ──
    location /health {
        proxy_pass http://ait_backend;
        proxy_set_header Host $host;

        # 15s 只在 health_detail = true 且缓存过期时才会被碰到：命中缓存的请求毫秒级返回，未能发起探测的请求
        # 最多等 2s 就拿到 200 {"status":"degraded"}。例外只有真正去跑探测的那一个请求，且分两种情况：
        #   - 探测最终返回（数据库只是慢）——它可能超过 15s 变成 504，每个 health_cache_secs 窗口至多一次；
        #   - 探测卡死（IO 挂死，busy_timeout 管不到）——整个进程生命周期只有这一次，之后 in-flight 标记拦住
        #     所有后续探测，日志里有且只有一条 warn 说明原因，/health 从此全是瞬时返回的 200 degraded。
        # 504 也是合格的不健康信号，但它是「实例看起来宕机」，而不是 Ait 自己的「降级」。
        # 想看到 Ait 的 200 degraded 而不是 504：把这个值提到 35s，覆盖 run_blocking 的 30s 截止。
        # 若拿它做 liveness 且不想因为数据库卡顿重启实例：保持 server.health_detail = false（默认值，不碰数据库）。
        proxy_read_timeout 15s;
    }

    # ── Authelia 验证子请求（internal，外部不可直接访问）──
    location = /authelia/auth {
        internal;
        proxy_pass http://authelia_backend/auth;  # Authelia 验证端点

        proxy_pass_request_body off;
        proxy_set_header Content-Length "";
        proxy_set_header X-Original-URI     $request_uri;
        proxy_set_header X-Original-Method  $request_method;
        proxy_set_header X-Forwarded-For    $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto  $scheme;
        proxy_set_header X-Forwarded-Host   $host;
        proxy_set_header X-Forwarded-URI    $request_uri;
    }

    # ── 所有其他路径 : Authelia 2FA 鉴权 ──
    location / {
        auth_request /authelia/auth;
        error_page 401 = /authelia/login;

        # Authelia 通过 Set-Cookie header 给出会话
        auth_request_set $user    $upstream_http_remote_user;
        auth_request_set $groups  $upstream_http_remote_groups;
        auth_request_set $name    $upstream_http_remote_name;

        proxy_pass http://ait_backend;
        proxy_set_header Host              $host;
        proxy_set_header X-Real-IP         $remote_addr;
        proxy_set_header X-Forwarded-For   $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        # Ait 读取此 header 识别管理用户身份
        proxy_set_header Remote-User       $user;

        # 必须大于 Ait 的 admin 上限（ADMIN_TIMEOUT_SECS，当前 45s）。
        # 这一层覆盖控制台的 /api/* 请求：低于 45s 时 nginx 会先于 Ait 的
        # 超时层给出 504，控制台就又回到"一个解释不了的失败"—— 而 Ait 那个
        # 带 request_id 的 408 是专门为了让失败可解释才存在的。
        # 注意不要为此单独建一个 location /api/：那样会绕过 auth_request，
        # /api/* 的管理接口就只能靠 Ait 自身保护了（它并不做这部分鉴权）。
        proxy_read_timeout 60s;
    }

    # ── Authelia 登录页面（401 时重定向）──
    location /authelia/ {
        proxy_pass http://authelia_backend/;
        proxy_set_header Host              $host;
        proxy_set_header X-Real-IP         $remote_addr;
        proxy_set_header X-Forwarded-For   $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
    }
}
```

> **提示**：如果 Ait 不是部署在同一台机器，将 `127.0.0.1:8000` 和 `127.0.0.1:9091` 替换为对应的实际地址。

## Authelia access_control 配置

在 Authelia 的 `configuration.yml` 中添加如下规则：

```yaml
access_control:
  default_policy: deny

  rules:
    # /v1/* 由 Ait 自身 API Key 鉴权，绕过 Authelia
    - domain: ait.example.com
      resources:
        - "^/v1(/.*)?$"
      policy: bypass

    # /health 健康检查，绕过 Authelia
    - domain: ait.example.com
      resources:
        - "^/health$"
      policy: bypass

    # 其他所有路径强制双因素鉴权
    - domain: ait.example.com
      policy: two_factor
```

## Ait 配置要点

```toml
[server]
# 如果 nginx 与 Ait 不在同一台机器，添加 nginx 所在 IP
trusted_proxies = ["127.0.0.1", "::1", "10.0.0.0/8"]

[auth]
# 控制 /v1/* 代理接口的 API Key 鉴权
# 与 nginx/Authelia 无关，始终独立生效
enabled = true

[security]
# 跨域场景（管理界面与 API 不同域名）时开启
cors_allowed_origins = ["https://ait.example.com"]
cors_allow_credentials = true
```

关键点：

- `[auth].enabled` **只影响** `/v1/*` 代理接口；`/api/*` 管理接口不再由 Ait 自身鉴权，完全依赖 nginx + Authelia。
- `trusted_proxies` 必须包含 nginx（或 CDN）的 IP，否则 `X-Forwarded-For` 不会被信任，日志中客户端 IP 会不准确。
- 如果管理界面与 API 在同一域名下（推荐），不需要配置 CORS。

## 验证清单

部署后按以下步骤验证：

| 步骤 | 命令 / 操作 | 预期结果 |
| ------ | ------------ | ---------- |
| 健康检查（无鉴权） | `curl https://ait.example.com/health` | `200 OK` |
| 代理接口无 key | `curl https://ait.example.com/v1/models` | `401 Unauthorized` |
| 代理接口有 key | `curl -H "Authorization: Bearer <key>" https://ait.example.com/v1/models` | `200 OK` + 模型列表 |
| 管理页未登录 | 浏览器访问 `https://ait.example.com/console/` | 重定向到 Authelia 登录页 |
| 管理页已登录 | 完成 2FA 后访问管理页 | 正常加载管理界面 |
| Remote-User | 登录后导出 Authelia 会话 cookie，`curl -b cookies.txt https://ait.example.com/api/stats` | 响应含 `"username":"<真实用户名>"`（nginx 会覆盖客户端传入的 `Remote-User`，仅用于 overview 问候语） |

## 常见问题

**Q: 关闭 `[auth].enabled` 后管理接口是否也直接暴露？**

A: 不是。`[auth].enabled` 只控制 `/v1/*`。`/api/*` 始终不经过 Ait 内置鉴权，由 nginx + Authelia 保护。
若 `auth.enabled = false`，外部未授权请求可以直接调用 `/v1/*`，但 `/api/*` 仍受 nginx 层保护。

**Q: Authelia 与 Ait 不在同一台机器可以吗？**

A: 可以。确保 nginx 的 `auth_request` 能够访问到 Authelia，且 Authelia 验证通过后 nginx 通过 `proxy_set_header Remote-User` 将用户身份转发给 Ait。Ait 不参与 session 验证。

**Q: 是否可以不用 Authelia，只用 nginx 基础认证？**

A: 可以。`Remote-User` header 只用于 overview 页面的问候语，不参与鉴权。只要 nginx 在转发请求时设置该 header 即可。例如：

```nginx
# 简单的 HTTP Basic Auth（不推荐生产使用）
location / {
    auth_basic "Ait Admin";
    auth_basic_user_file /etc/nginx/.htpasswd;
    set $auth_user $remote_user;
    proxy_pass http://ait_backend;
    proxy_set_header Remote-User $auth_user;
}
```
