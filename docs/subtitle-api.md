# MacDesk 本机字幕接口（Subtitle API v1）

MacDesk 可以在 `127.0.0.1` 上开放一个带令牌保护的 HTTP 接口，让**其他本机软件**把字幕/歌词推送到灵动岛显示。播放器不需要接入 SMTC、不需要把音频交给 MacDesk，也不需要实现 Windows 系统媒体控件。

> 当前版本：API v1（`apiVersion: 1`）。接口默认关闭，需要先在 MacDesk 中启用。

## 1. 启用与发现

### 1.1 打开开关

1. 打开 MacDesk → **设置 → 灵动岛 → 常用**。
2. 打开 **本机字幕接口**。
3. 首次启用时，MacDesk 会自动生成 64 位十六进制随机令牌并保存到配置。服务只监听 IPv4 回环地址 `127.0.0.1`。
4. 需要把地址和令牌交给其他程序时，点 **复制字幕接口连接信息**，剪贴板会得到：

```json
{
  "baseUrl": "http://127.0.0.1:47800",
  "token": "<64位十六进制令牌>"
}
```

### 1.2 发现文件（推荐其他程序读取）

服务实际启用后，MacDesk 会写发现文件：

```text
%APPDATA%\MacDesk-RS\subtitle-api.json
```

（即配置目录下的 `subtitle-api.json`；如果配置目录被重定向，以实际配置目录为准。）

字段说明：

| 字段 | 类型 | 说明 |
|---|---|---|
| `apiVersion` | number | 固定 `1` |
| `pid` | number | 当前 MacDesk 进程 PID |
| `host` | string | 固定 `"127.0.0.1"` |
| `port` | number | 实际监听端口（默认配置为 47800；端口被占用时会向后自动顺延最多 20 个端口，`0` 表示由系统分配） |
| `baseUrl` | string | 直接可用：`http://127.0.0.1:<实际端口>` |
| `token` | string | 请求用的 Bearer 令牌 |
| `docs` | string | 固定 `"docs/subtitle-api.md"` |
| `updatedAtUnixMs` | number | 发现文件写入时的 Unix 毫秒时间戳 |

发现文件在服务关闭或 MacDesk 正常退出时删除。异常退出可能留下旧文件，**调用前先请求 `GET /v1/health` 确认服务存活**；连接失败就重新读取或提示用户开启服务。

### 1.3 配置项（一般不需要手改）

配置文件 `%APPDATA%\MacDesk-RS\config.json`：

```json
{
  "subtitleApi": {
    "enabled": false,
    "port": 47800,
    "token": ""
  }
}
```

- `enabled`：默认 `false`。
- `port`：默认 `47800`；低于 1024 的非零端口会在启动加载时改回默认端口。推荐保持默认，通过发现文件获取实际端口。
- `token`：启用且为空时自动生成；也允许手填 16~256 个可见 ASCII 字符（不能含空格）。要轮换令牌：退出 MacDesk，清空配置里的 `token`，重新启动并在需要时关闭再打开开关。

## 2. 基本约定

- 协议：HTTP/1.1，仅 IPv4 回环 `127.0.0.1`，没有 HTTPS，不对外网开放。
- 请求体编码：UTF-8 JSON。
- 响应编码：`application/json; charset=utf-8`。
- 不保持连接（`Connection: close`）；每个请求使用一个独立 TCP 连接即可。
- **不支持 CORS**：浏览器网页不能跨域直接调用，这是有意设计，避免任意网页借本机接口弹字幕。桌面程序、脚本、服务、带网络权限的本地程序可以直接调用。
- 认证（所有接口都必须带，包括健康检查）二选一：
  - `Authorization: Bearer <token>`
  - `X-MacDesk-Token: <token>`
- 请求上限：
  - 请求头 ≤ 16 KiB；
  - 请求体 ≤ 64 KiB；
  - 不支持 `Transfer-Encoding`（包括 chunked），必须给 `Content-Length`。
- 同时只维护 **一条外部字幕**：后到的 `POST /v1/subtitle` 直接覆盖上一条，不排队、不保留历史。
- 字幕到达后独立计时，到期自动隐藏；`ttl_ms` 从 MacDesk 收到并处理请求时开始算。
- 字幕是纯文本，不是 HTML/Markdown/富文本；`\n` 可保留。长文本会按实际字体自动换行：**收到字幕不会自动展开灵动岛**；收起时内容直接在紧凑胶囊内换行增高显示完整，极长内容在胶囊内纵向滚动；只有用户点击胶囊才会展开媒体详情面板。
- 需要 MacDesk 正在运行且**灵动岛已启用**才能看到效果。MacDesk 锁屏时推送会被忽略；服务不会因此返回错误，仍会返回 `200`（表示已受理请求）。

## 3. 接口清单

| 方法 | 路径 | 作用 | 认证 |
|---|---|---|---|
| `GET` | `/v1/health` | 健康检查/接口能力 | 需要 |
| `POST` | `/v1/subtitle` | 推送或替换当前字幕 | 需要 |
| `DELETE` | `/v1/subtitle` | 立即清除当前字幕 | 需要 |

任何其他路径返回 `404`；已知路径使用不支持的方法返回 `405`。

### 3.1 健康检查

```http
GET /v1/health HTTP/1.1
Host: 127.0.0.1:47800
Authorization: Bearer <token>
```

成功响应 `200 OK`：

```json
{
  "ok": true,
  "service": "macdesk-subtitle-api",
  "apiVersion": 1,
  "pid": 12345,
  "limits": {
    "maxTextChars": 1000,
    "maxTranslationChars": 1000,
    "maxSourceChars": 64,
    "defaultTtlMs": 5000,
    "minTtlMs": 200,
    "maxTtlMs": 600000
  }
}
```

可用它确认服务存活、令牌是否有效，以及当前版本的限制值。

### 3.2 推送字幕

```http
POST /v1/subtitle HTTP/1.1
Host: 127.0.0.1:47800
Authorization: Bearer <token>
Content-Type: application/json; charset=utf-8
Content-Length: <字节数>

{
  "text": "这是一句字幕",
  "translation": "This is a subtitle line",
  "source": "my-player",
  "ttl_ms": 5000
}
```

请求头 `Content-Type` 的基础类型必须是 `application/json`（可带 `; charset=utf-8`）。

字段：

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `text` | string | 是 | 主字幕文本。去首尾空白后 1~1000 个 Unicode 字符（`chars()` 计数，不是字节数）；不能包含 NUL；不能全为空白/换行。 |
| `translation` | string / null | 否 | 译文。去首尾空白后最多 1000 字符；空字符串或全空白等价于没有译文。 |
| `source` | string | 否 | 来源标识，最多 64 字符；无媒体信息时显示在展开面板副标题。空/省略显示“通过本机字幕接口推送”。 |
| `ttl_ms` | number | 否 | 显示时长（毫秒），默认 `5000`；范围 `200`~`600000`（10 分钟）。必须是整数。 |

处理规则：

- `\r\n` 和单独的 `\r` 会统一为 `\n`；`text`、`translation`、`source` 会去掉首尾空白。
- 未在表中列出的 JSON 字段会被忽略，便于以后向前兼容；不要依赖它们当前有作用。
- 成功后立即替换当前外部字幕并开始计时。
- 返回 `200 OK`：

```json
{
  "ok": true,
  "accepted": true,
  "sequence": 12,
  "ttlMs": 5000
}
```

`sequence` 是本次 MacDesk 运行期间的递增序号（从 1 开始，重启归零），只用于调试/关联；`accepted: true` 表示请求已受理。`visible` 不在响应里：是否实际可见还取决于灵动岛是否启用；优先级规则见第 4 节。

典型用法：**每当你的软件要换一行字幕时，就调用一次** `POST /v1/subtitle`，把这一行的文本和下一句出现前所需的时长传进来。暂停或停止播放时调用 `DELETE /v1/subtitle`。`ttl_ms` 给得比预计显示时间长一点可作为心跳；若程序崩溃，字幕最多在 TTL 后自动消失。

### 3.3 清除当前字幕

```http
DELETE /v1/subtitle HTTP/1.1
Host: 127.0.0.1:47800
Authorization: Bearer <token>
```

请求体可以为空，`Content-Length` 可省略；响应 `200 OK`：

```json
{"ok": true}
```

清除是幂等的：本来没有字幕也返回 `200`。它只清除外部接口推送的字幕，不影响 SMTC 媒体、在线匹配歌词或手动导入的 LRC。

## 4. 在灵动岛上的显示行为

- **收起状态（紧凑胶囊）**：显示为“紫色圆点 + 字幕”的紧凑胶囊，宽度按文本长度在 176~320 逻辑像素间自适应；不依赖媒体模块是否启用，也不要求当前有音乐在播。
- **收起时的长字幕**：胶囊内文字按实际 DirectWrite 字体测量结果**完整换行**，胶囊随行数向下增高，**不会自动打开灵动岛**。主字幕与译文都完整显示，翻译使用稍小一号字体；上限约 260 逻辑像素高，超过后在胶囊内部自动纵向循环滚动并显示细滚动条，效果与展开面板中的滚动一致。点击胶囊才会展开媒体页看详情，点击/右击收起后仍回到完整多行的紧凑胶囊。
- **优先于媒体/计时器/通知等普通紧凑槽位**；但如果摄像头或麦克风正在被使用且通知模块启用，隐私指示器仍优先于外部字幕。
- 音量/亮度 OSD、耳机连接等短暂浮层会临时盖住它，浮层结束后若未到期会重新显示。
- **展开状态**（点击胶囊或已有展开中的媒体页）：字幕替换媒体页的歌词条：
  - 主字幕与译文都按真实 DirectWrite 字体测量结果逐行换行（不是按字节切）；歌词条高度随行数增长，面板整体高度、进度条与播放控制一起下移，不重叠；有 `translation` 时，上行主字幕、下行译文；
  - 下方如果是普通音频，歌手/标题/进度/播放控制保持正常，外部字幕只临时占用歌词显示区；
  - 如果没有 SMTC 媒体，顶部显示“外部字幕”和 `source`，底部显示“由本机字幕接口推送 · 到期自动隐藏”，不显示虚假的进度/播放控制。
- **极长字幕（超出高度上限）**：收起胶囊上限约 260 逻辑像素（此时窗口约 278 像素高）；展开面板字幕区最高 360 逻辑像素（整体约 566 逻辑像素）。超过上限后不是截断，而是在字幕区域内自动纵向循环滚动：顶部停留 1.4 秒 → 以 28 像素/秒向下滚 → 底部停留 1.4 秒 → 滚回顶部，右侧细滚动条显示当前位置。极长内容请设置足够的 `ttl_ms`，例如 10 行以上通常需要 10 秒以上才能完整滚动一遍。
- 外部字幕显示期间**优先于**当前曲目已匹配的在线歌词/本地 LRC；清除或到期后恢复原有歌词显示。
- 超过 `ttl_ms` 自动隐藏；调用 `DELETE` 或再次 `POST` 立即替换。
- MacDesk 会话锁定期间推送被忽略；解锁后不会补播已错过的字幕。
- 灵动岛被禁用、被前台顶栏遮挡或处于隐藏布局时，接口仍会受理请求，但不保证可见。

## 5. 错误响应

错误统一为：

```json
{
  "ok": false,
  "error": {
    "code": "unauthorized",
    "message": "缺少或错误的 Bearer 令牌；请使用 Authorization: Bearer <token> 或 X-MacDesk-Token: <token>"
  }
}
```

| HTTP 状态 | `error.code` | 触发场景 |
|---|---|---|
| `400` | `invalid_json` | 请求体不是有效 JSON、为空、缺少 `text` 或字段类型错误 |
| `400` | `invalid_request` | HTTP 请求格式错误、`text` 为空/超长、`translation`/`source` 超长、`ttl_ms` 越界、含 NUL 等 |
| `401` | `unauthorized` | 缺少/错误的 Bearer 令牌（响应带 `WWW-Authenticate: Bearer realm="MacDesk Subtitle API"`） |
| `404` | `not_found` | 未知路径 |
| `405` | `method_not_allowed` | 路径存在但方法不对；带有效认证的 `OPTIONS` 也返回该错误（不提供 CORS；未认证的 `OPTIONS` 会先得到 `401`） |
| `413` | `payload_too_large` | `Content-Length` 超过 64 KiB |
| `415` | `unsupported_media_type` | `POST /v1/subtitle` 的 `Content-Type` 不是 `application/json` |
| `431` | `headers_too_large` | 请求头超过 16 KiB |

说明：`415` 检查在业务校验前；`401` 在所有接口路由前检查。对于不带 `Content-Length` 的 POST，请求体会被当作 0 字节，随后通常会得到 `400 invalid_json`；建议显式发送正确的字节长度。

## 6. 调用示例

以下示例都假设服务已启用。优先读取发现文件，不要硬编码令牌。

### 6.1 PowerShell（Windows PowerShell 5.1 / PowerShell 7）

```powershell
$api = Get-Content "$env:APPDATA\MacDesk-RS\subtitle-api.json" -Raw -Encoding UTF8 | ConvertFrom-Json
$headers = @{ Authorization = "Bearer $($api.token)" }

# 健康检查
Invoke-RestMethod -Method Get -Uri "$($api.baseUrl)/v1/health" -Headers $headers

# 推送字幕（用 UTF-8 字节避免 5.1 把中文编错）
$payload = @{
    text        = "生活不止眼前的苟且"
    translation = "Life is more than the present struggle"
    source      = "my-player"
    ttl_ms      = 4000
} | ConvertTo-Json -Compress
$bytes = [System.Text.Encoding]::UTF8.GetBytes($payload)
Invoke-RestMethod -Method Post -Uri "$($api.baseUrl)/v1/subtitle" `
    -Headers $headers -ContentType "application/json; charset=utf-8" -Body $bytes

# 停止字幕
Invoke-RestMethod -Method Delete -Uri "$($api.baseUrl)/v1/subtitle" -Headers $headers
```

### 6.2 curl

```bash
TOKEN="<从 subtitle-api.json 读取的 token>"
BASE="http://127.0.0.1:47800"

curl -sS -H "Authorization: Bearer $TOKEN" "$BASE/v1/health"

curl -sS -X POST "$BASE/v1/subtitle" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json; charset=utf-8" \
  --data-binary '{"text":"下一句字幕","translation":"next caption","ttl_ms":4000}'

curl -sS -X DELETE -H "Authorization: Bearer $TOKEN" "$BASE/v1/subtitle"
```

Windows `cmd.exe` 下把 `curl` 换成 `curl.exe`；大括号 JSON 注意转义，或把 JSON 存入 UTF-8 文件后用 `--data-binary "@cue.json"`。实际端口以发现文件为准。

### 6.3 Python 3（标准库，无第三方依赖）

```python
import json
import os
import urllib.request

discovery = os.path.join(os.environ["APPDATA"], "MacDesk-RS", "subtitle-api.json")
with open(discovery, "r", encoding="utf-8") as file:
    api = json.load(file)

def call(method, path, payload=None):
    data = None if payload is None else json.dumps(payload, ensure_ascii=False).encode("utf-8")
    request = urllib.request.Request(
        api["baseUrl"] + path,
        data=data,
        method=method,
        headers={
            "Authorization": "Bearer " + api["token"],
            "Content-Type": "application/json; charset=utf-8",
        },
    )
    with urllib.request.urlopen(request, timeout=3) as response:
        return json.loads(response.read().decode("utf-8"))

print(call("GET", "/v1/health"))
call("POST", "/v1/subtitle", {
    "text": "当前这句字幕",
    "translation": "the current subtitle",
    "source": "my-player",
    "ttl_ms": 4000,
})
# call("DELETE", "/v1/subtitle")
```

### 6.4 播放器接入建议

播放器在自己的字幕/歌词切换点调用 `POST /v1/subtitle` 即可；不需要 MacDesk 知道音频文件或播放器 SDK：

1. 软件启动时读取发现文件并调用 `/v1/health`；连不上说明 MacDesk 未启动、接口未启用或文件过期。
2. 每次显示新字幕时推送整句；不要每个音频帧都请求，按字幕行变化或最多每 200ms 更新一次即可。
3. 暂停时停止推送并在 TTL 后自动消失，或立即 `DELETE`；程序退出前调用 `DELETE`。
4. 若句子可能停留较久，用 `ttl_ms` 设为预计停留时间 + 500~1000ms；持续播放时若同一句跨很久，可重新 POST 续期。

## 7. 安全说明

- 只绑定 `127.0.0.1`，不接受局域网/公网连接。
- 强制 16~256 位可见 ASCII 令牌；默认 64 位十六进制由 Windows 系统 CSPRNG 生成。
- 令牌明文保存在 `config.json` 与 `subtitle-api.json` 中，同用户的本机进程可以读取；该接口不是多用户隔离方案，不要在对同用户恶意程序敏感的机器上长期开启。
- 接口不提供读取能力：只能推字幕、清字幕和做健康检查，不会把剪贴板、文件、媒体元数据或其它数据交给调用方。
- 不处理 CORS，避免网页被利用来向本机接口塞字幕。
- 如需停用：关闭 **设置 → 灵动岛 → 常用 → 本机字幕接口**。服务停止后端口不再监听，发现文件被删除。

## 8. 资源占用与运行模型

这个接口不是静态文件服务，也不是后台轮询任务；它是一个**按需响应的本机常驻监听器**，并且只在你手动打开开关后才存在。

- **默认关闭（旧配置升级后也是关闭）**：不创建服务线程、不打开监听端口、不写 `subtitle-api.json`、不生成令牌。设置页只是保存一个 `enabled: false`；主循环只有一次极轻量的开关/状态比较，没有额外后台任务。
- **开启但没有任何软件连接**：只有 **1 个服务线程 + 1 个 `127.0.0.1` 监听 socket**。线程阻塞在系统 `accept` 上等待连接：
  - 不轮询、不忙等、不使用定时器；
  - 不发起任何网络请求（无外网、无心跳）；
  - 不解析 JSON、不写文件、不触发灵动岛重绘；
  - 主循环只做一次无分配的状态比较和一次非阻塞空队列检查，耗时是常数级，不随运行时间增长。
- **收到请求时**：在既有服务线程中解析这一条请求、发送一个事件并 `PostMessageW` 唤醒主窗口一次；不创建额外进程，也不为每个请求预分配线程池或连接池。
- **显示普通字幕期间**：只有灵动岛到期时间参与现有主循环的最近截止时间计算；到期清理后恢复零字幕定时任务。仅当收起胶囊或展开面板中的字幕高度超过各自上限而进入自动纵向滚动时，滚动期间才会以约 30fps（33ms）重绘并在滚动结束后停止。**换行/增高显示本身不会触发灵动岛自动展开，也不会产生持续动画。**
- **关闭开关或退出 MacDesk**：置停止标记并用一次本机连接唤醒 `accept`，等待线程退出、释放监听端口、删除发现文件；关闭后不再存在该服务线程和 socket。

因此接口本身**不增加任何周期唤醒、不产生可见 CPU 占用**，也不会因开启接口本身触发 UI 重绘或外网流量。需要说明的是：要能“随时被其他软件连接”，只要开关打开，就必须常驻一个阻塞监听线程和一个本地监听 socket，这是固定且极小的内核/线程栈开销；它不随是否连接或连接次数增长。如果你连这一项常驻也不想承担，保持默认关闭即可，只有需要字幕推送时才打开。

## 9. v1 已知边界

- 不支持一次上传整段时间轴/整首 LRC 自动排程；由调用方在合适的时刻逐句推送（或使用 TTL 自动过期）。
- 不支持字幕队列、优先级、多路独立字幕、富文本/字体/颜色/位置自定义。
- 不支持回读当前字幕内容（没有 `GET /v1/subtitle`）；只返回受理结果。
- 不支持 HTTPS 与跨机器调用。
- 服务监听线程处理单个请求是顺序的，每个连接读/写超时 2 秒；请勿并发轰炸或发送超大/阻塞请求。
- 灵动岛禁用或会话锁定时，接口可以受理请求但不会补显示；客户端应以用户实际开启灵动岛为前提。
