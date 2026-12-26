# Flowy AIPC（agent2api-wasm-flowyaipc）

接入 Flowy AIPC（`server.flowyaipc.com`）的 agent2api 提供商插件。首版 0.1.0。

## 为什么重写

旧插件三个硬伤（用户抓包报告）：

1. 主域名已从 `server.flowyaipc.cn` 迁到 `server.flowyaipc.com`，旧插件写死 `.cn` 且 `wasm.json` origins 只放行 `.cn` → 宿主直接拦。
2. **免费账号禁止创建 API Key**（`POST /claw/user/apiKeys` → 403 `error.api_key.not_allowed`），旧插件靠 API Key 走对话 → 卡在 `api_key_missing`。
3. **关键修复点**：对话接口可以直接用网页登录 JWT 做 `Authorization: Bearer`，**不需要 API Key**。

> 出口提醒：`.com` 是跨境链路、**整段抖动**（实测有几分钟内所有请求连 TCP 443 都建不起来、全部超时，与是否带 Authorization 无关；也有时段直连全通）。**成因未定**，不要当成"域名被墙"或"带 Bearer 才被阻断"——这两种推断都已被对照实验证伪。插件只用宿主 `http.v1` 发请求并做退避重试；部署时若直连不稳定，给账号配网关级出口代理即可（插件本身不实现代理）。

## 契约（以 `插件文档/flowyaipc-接口与实现记录.md` 实测为准）

- `BASE = https://server.flowyaipc.com`，`V1 = https://server.flowyaipc.com/claw/v1`
- 外层信封 `{code,data,msg}`：**成功时 `code` 是 200（不是 0）**，实测 `{"code":200,"msg":"Success",...}`；判定成功用 `code==0 || code==200`，其余算失败。**对话接口 `chat/completions` 是标准 OpenAI 格式，没有外层信封**。
- 发码：`POST /claw/user/getEmailRegisterValidCode` 体 `{email, channel:"flowy", app:"flowymes"}` → `data` = `validCodeReqNo`（字符串）
- 登录：`POST /claw/user/doLoginByEmail` 体 `{email, validCode, validCodeReqNo, channel:"flowy", device:"", app:"flowymes"}` → `data` = JWT 字符串（约 30 天有效，无 refresh）
- 账号：`GET /claw/user/me`（Bearer JWT）→ `data` 含 `id`（数字，如 6914）/`email`/`nickname`/`currentPlan`
- 模型：`GET /claw/model/availableListClaw?category=1` → `data.cloud[]`，模型 id 用 `id`（带 `AIPC-` 前缀，**不剥**），`extra` 是 JSON **字符串**含 `input`（数组如 `["text","image"]`）/`reasoning`/`max_tokens`/`context_window`/`reasoning_effort`（数组）
- 对话：`POST /claw/v1/chat/completions`，Bearer 用网页 JWT，强制 `stream:true` + `stream_options.include_usage:true`；上游 chunk 的 `model` 是 `deepseek-v4-flash` 这类**不带 `AIPC-` 前缀的裸名**，插件在输出侧改回请求模型名
- 余额：`GET /claw/credits/balance` → `data.balance`（数字，5520 量级）
- 签到（**实测开放**）：`GET` 会 404，`POST /claw/credits/checkin`（Bearer，体 `{}`）→ `data={alreadyCheckedIn,balance,checkInAt,dayKey,grantedPoints}`。`capabilities.checkin=true`；`grantedPoints>0`→done「+N 积分」、`alreadyCheckedIn&&grantedPoints==0`→done「今日已签到」、其他→inactive。走普通 http，**不需要 checkin 专用能力**

## 网络与重试

`.com` 跨境链路**整段抖动**（偶发几分钟连 TCP 443 都建不起来、全部超时；也有时段直连全通；与是否带 Authorization 无关，成因未定）。所有 `/claw/*` 请求带指数退避重试（800ms→1600ms，最多 3 次，仅对超时/连接失败/5xx）；**429 是限流不自动重试**——发码 429 直接返回「验证码发送过于频繁，请约 1 分钟后再试」，不吞成 pending。超时：普通 20s、对话整体 300s。**插件不实现代理**（宿主 http.v1 不支持按请求配代理）；如需代理，在网关给账号配 `proxy:{source:"custom",host:"127.0.0.1",port:17890,protocol:"http"}`。

## 能力

- 登录：邮箱验证码（窗口内填邮箱 → 填验证码，`login.interaction.v1` 两步，**不跳网页**）+ 粘贴网页登录 JWT
- `account.normalize` / `account.view` / `account.identity`（identity=`flowyaipc-<user_id>`）/ `token.ensure`（JWT 无续期，`token.refresh` 返回 `refresh_unsupported`）
- `models.list` / `models.refresh`：读 `extra` 的 JSON 字符串，`supportsImages` 看 `extra.input` 是否含 `image`，`supportsToolCall:true` + `toolCallEmulated:false`（上游真 OpenAI tools，不做文本模拟），`maxInputTokens`←`context_window`（缺省 64000）、`maxOutputTokens`←`max_tokens`（缺省 8192）；坏 `extra` 的模型跳过并记 warning
- `usage.query`：积分余额（只读，无周期重置不编 resetsAt）
- `conversation`（`chat.stream`）：标准 OpenAI SSE 原样透传 + 只做三件必要加工——① 强制 stream+include_usage；② `messages`/`tools`/`tool_choice`/`temperature`/`max_tokens`/`reasoning_effort` 原样透传；③ 每个 chunk 的 `model` 改回请求名。带 pending 缓冲（首个有意义 delta 前不出 200）、`error` chunk / `content_filter` 抛错、`[DONE]` 收尾

## 声明能力（wasm.json requires）

只用直接 `http.v1` + `state.v1`（登录 flow 状态 CAS）+ `random.v1`（step nonce）+ `clock.v1` + `catalog.v1` + `chat.stream.v1` + `login.forms.v1` + `login.interaction.v1` + `errors.v1`。**没有用 `session_get/put` 或账号锁，故不声明 `sessions.v1`/`locks.v1`**（最小权限）。

## 构建

```bash
cd .. && CARGO_TARGET_DIR=$PWD/target node build.mjs flowyaipc
```

产物：`dist/agent2api-wasm-flowyaipc-0.1.0-wasm32-unknown-unknown.zip`
