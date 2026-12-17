# Spec Delta

## MODIFIED Requirements

### Requirement: 目标模型与发送路径

系统 SHALL 支持群与用户两类 QQ 目标；两者同时存在于同一 QQ leg 时群优先。群消息 SHALL 发往 `/v2/groups/{group_openid}/messages`，用户消息 SHALL 发往 `/v2/users/{openid}/messages`。目标 SHALL 在 `trim` 后非空、字符数不超过 128，且仅包含 ASCII 字母、数字、下划线与连字符；非法目标 SHALL 在通道目标保存、绑定写入、快照/提交校验及发送前被拒绝。

#### Scenario: 群与用户同时存在

- **WHEN** 同一 QQ leg 的目标同时包含群与用户
- **THEN** 系统只发送到群路径

#### Scenario: 非法目标

- **WHEN** 通道保存快照中的目标或绑定身份包含空格、斜杠或其他非允许字符
- **THEN** 系统拒绝该 target 或拒绝绑定写入，并记录配置错误

#### Scenario: 快照只有用户目标

- **WHEN** QQ leg 只包含用户 `openid`
- **THEN** 系统逐个发送到用户消息路径

### Requirement: QQ Host 必须安全且规范

QQ API 默认地址 SHALL 为 `https://api.bot.qq.com`。自定义地址 SHALL 只允许 `https`、主机存在、默认端口 443、路径为空或 `/`、无用户信息、无查询分隔符（即使空 `?`）与无锚点（即使空 `#`）。管理端 SHALL 把通过校验的主机规范化为小写 `https://{host}`（去除 `:443` 与尾斜杠）并写回运行期设置与投递账号，且校验主机在 `QQ_ALLOWED_HOSTS` 白名单中；`account_key`、token 缓存、频控器与分片身份 SHALL 共用同一规范化主机结果。

#### Scenario: 非 HTTPS 地址

- **WHEN** 机器人或运行期设置提交 `http://api.bot.qq.com`
- **THEN** 系统拒绝该地址

#### Scenario: 非白名单主机

- **WHEN** 提交的主机不在 `QQ_ALLOWED_HOSTS`
- **THEN** 系统拒绝保存

#### Scenario: 主机规范化写回

- **WHEN** 管理员提交 `https://API.BOT.QQ.COM:443/`
- **THEN** 系统保存 `https://api.bot.qq.com`，并使同一机器人在 token 缓存、频控与分片中共享身份

#### Scenario: 空查询或锚点

- **WHEN** 提交 `https://api.bot.qq.com?` 或 `https://api.bot.qq.com#`
- **THEN** 系统拒绝保存

### Requirement: 机器人账号级频控

系统 SHALL 按 QQ 投递账号的 `app:{规范化 host}:{appid}` 独立限流，同时执行 1 秒 QPS 滑动窗口、60 秒 QPM 滑动窗口与最小发送间隔。默认 QPS 5、QPM 30、最小间隔 0.21 秒；QPS/QPM 最小 1，最小间隔非负。每次实际请求（含发送、重试与生成绑定分享链接）前 SHALL 在获取令牌之后申请许可；更新参数 SHALL 保留已有窗口，避免瞬时放行双倍配额。

#### Scenario: QPS 达到上限

- **WHEN** 同一 QQ 投递账号在 1 秒内达到 QPS 上限
- **THEN** 下一次发送等待窗口释放

#### Scenario: 更新频控参数

- **WHEN** 管理员修改 QPS/QPM/最小间隔
- **THEN** 新参数立即生效，但已记录的窗口继续参与限制

#### Scenario: 两个账号互不影响

- **WHEN** 两个 QQ 投递账号同时发送
- **THEN** 它们使用各自的限流窗口

#### Scenario: 分享链接请求也受限流

- **WHEN** 同一 QQ 账号在频控窗口内频繁生成绑定分享链接
- **THEN** 生成链接请求与普通发消息共享账号级 limiter 并在许可前等待

### Requirement: 生成绑定分享链接

系统 SHALL 使用 `POST /v2/generate_url_link` 与 `{callback_data}` 生成绑定链接；返回的 `data.url` SHALL 为 `https` 且域名为 `qq.com` 或其子域。每次实际请求前 SHALL 在获取有效令牌之后申请该账号级 limiter 许可（含 401 刷新令牌后的重试）；401 SHALL 刷新令牌后重试一次；非 200 SHALL 返回平台错误。

#### Scenario: 返回非 QQ 域名

- **WHEN** 平台返回的链接域名不是 `qq.com` 或其子域
- **THEN** 系统拒绝该链接

#### Scenario: 生成链接时令牌过期

- **WHEN** 生成链接返回 401
- **THEN** 系统刷新令牌并重试一次

#### Scenario: 生成链接受账号频控

- **WHEN** 同一 QQ 账号连续生成绑定分享链接
- **THEN** 每次请求前按账号 limiter 等待许可，不绕过 QPS/QPM/最小间隔
