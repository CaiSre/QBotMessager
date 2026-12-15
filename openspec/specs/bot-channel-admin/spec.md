# bot-channel-admin Specification

<!-- 基线证据：backend/src/api/admin.rs、backend/src/services/qq_bind.rs、backend/src/api/qqbot.rs、backend/src/plugins/custom.rs、backend/tests/admin_it.rs、backend/tests/qqbot_it.rs（HEAD 7930841） -->

## Purpose

管理机器人配置、接入通道、Webhook 凭据轮换、绑定码生成与 QQ 回调绑定，并允许超管启停内置插件。

## Requirements

### Requirement: 管理端请求体与字段上限

管理端 JSON 请求体 SHALL 限制为 128 KiB；Content-Type 错误或反序列化失败返回 422，超过上限返回 400。字段长度 SHALL 按字符数校验：机器人名称与 AppID 不超过 128，AppSecret 不超过 512，默认目标最多 50 个。

#### Scenario: 请求体超限

- **WHEN** 管理端请求体超过 128 KiB
- **THEN** 系统返回 400

#### Scenario: 字段过长

- **WHEN** 机器人名称超过 128 字符
- **THEN** 系统返回 422

### Requirement: 创建机器人

`POST /api/bot-profiles` SHALL 要求 `name`、`qq_appid`、`qq_app_secret`。QQ 地址 SHALL 经校验并规范化为小写 `https://{host}`，主机必须在 `QQ_ALLOWED_HOSTS` 白名单；默认目标 SHALL 逐个校验。AppID 在同一 owner 内必须唯一，冲突返回 409「该 AppID 已绑定到您的其他机器人」。AppSecret SHALL 加密保存，创建成功返回 201。

#### Scenario: 非白名单 QQ 主机

- **WHEN** 提交的 QQ 地址主机不在白名单
- **THEN** 系统拒绝创建

#### Scenario: AppID 重复

- **WHEN** 同一 owner 已存在相同 AppID 的机器人
- **THEN** 系统返回 409

#### Scenario: 创建成功

- **WHEN** 字段与地址校验通过
- **THEN** 系统加密保存 AppSecret 并返回 201

### Requirement: 机器人列表、更新与删除

机器人列表 SHALL 返回 `qq_app_secret_masked` 与 `has_secret`，不得返回明文；密文或 `plain1:` 值固定显示 `********`，普通短值按首尾各 2 位掩码。PATCH SHALL 对缺省字段保持不变；AppSecret 传空串表示清空，非空则加密替换；修改 AppID、域名或密钥后 SHALL 清理旧 QQ 令牌缓存。删除 SHALL 先删除该机器人的全部通道，再删除机器人，审计详情记录 `channel_ids`。

#### Scenario: 查看机器人列表

- **WHEN** 用户请求机器人列表
- **THEN** 响应只含掩码密钥与 `has_secret`，不含明文

#### Scenario: 更新密钥

- **WHEN** PATCH 提交空字符串 `qq_app_secret`
- **THEN** 系统清空该机器人的密钥

#### Scenario: 删除机器人

- **WHEN** 管理员删除机器人
- **THEN** 系统级联删除其通道并写审计

### Requirement: 创建接入通道

`POST /api/channels` SHALL 要求插件存在且已启用；`push_source` 不超过 64 字符；`auth_mode` 只接受 `signature` 或 `token`，缺省为 `signature`。创建成功返回 201，Webhook token 与签名密钥 SHALL 只在该响应中出现一次。Webhook token SHALL 为 24 字节 urlsafe-base64（约 32 字符），数据库只存 SHA-256 十六进制。

#### Scenario: 插件未启用

- **WHEN** 为未安装或已停用的插件创建通道
- **THEN** 系统拒绝创建

#### Scenario: 创建成功

- **WHEN** 参数合法
- **THEN** 系统返回 201 与一次性明文凭据，数据库只保存 token 摘要

### Requirement: 通道列表、更新、轮换与删除

通道列表 SHALL 不返回明文 token；路径凭据插件 SHALL 以 `{token}` 占位符展示。`webhook_base` SHALL 只使用运行期 `public_base_url`，未配置时返回相对路径，不得信任请求 Host。PATCH SHALL 只支持修改 `enabled` 与 `bot_profile_id`，改绑时校验目标归属。轮换 SHALL 重新生成 token，并按插件逻辑轮换签名密钥，返回新的明文凭据。删除 SHALL 写审计。

#### Scenario: 未配置公开地址

- **WHEN** `public_base_url` 为空
- **THEN** Webhook 地址返回相对路径

#### Scenario: 轮换凭据

- **WHEN** 管理员轮换通道
- **THEN** 系统生成新 token 与新签名密钥，并只在响应中返回一次

#### Scenario: 改绑机器人

- **WHEN** PATCH 把通道改绑到不属于当前用户的机器人
- **THEN** 系统拒绝该操作

### Requirement: 生成绑定码

`POST /api/bot-profiles/{bot_id}/bind-codes` SHALL 生成 8 位绑定码，字符集去掉 `0`、`O`、`1`、`I`，有效期 600 秒；碰撞最多重试 3 次。生成前 SHALL 清理该机器人的过期会话，并向 QQ 换取带 `callback_data` 的分享链接；链接失败 SHALL 删除会话并返回 502。

#### Scenario: 生成成功

- **WHEN** 机器人归属正确且 QQ 返回有效分享链接
- **THEN** 系统返回绑定码与分享链接，绑定码 600 秒后过期

#### Scenario: 分享链接失败

- **WHEN** QQ 分享链接接口失败
- **THEN** 系统删除刚创建的绑定会话并返回 502

### Requirement: 查询绑定码状态

`GET /api/bot-profiles/{bot_id}/bind-codes/{code}` SHALL 返回 `pending`、`bound` 或 `expired`；不存在或已失效返回 404「绑定码不存在或已失效」；状态为 `bound` 时返回 `openid`。

#### Scenario: 已绑定

- **WHEN** 绑定码已被使用
- **THEN** 响应状态为 `bound` 并包含 `openid`

#### Scenario: 绑定码不存在

- **WHEN** 查询不存在或已过期的绑定码
- **THEN** 系统返回 404

### Requirement: QQ 回调端点

`POST /qqbot/callback` SHALL 不经过登录鉴权，请求体上限 1 MiB；缺少 `X-Bot-Appid` 返回 400，非法 JSON 返回 400，未知 AppID 返回 404。`op` 不是 0 或 13 时 SHALL 直接 ACK；`op=13` 返回 `{plain_token, signature}`；`op=0` 必须带 `X-Signature-Ed25519` 与 `X-Signature-Timestamp`，签名错误返回 401。ACK 固定为 `{"op":12,"d":0}`。

#### Scenario: 回调验证

- **WHEN** 收到 `op=13` 请求
- **THEN** 系统返回由 AppSecret 派生的 Ed25519 签名与 `plain_token`

#### Scenario: 签名错误

- **WHEN** `op=0` 请求的 Ed25519 签名不匹配
- **THEN** 系统返回 401

#### Scenario: 未知 AppID

- **WHEN** `X-Bot-Appid` 不匹配任何机器人
- **THEN** 系统返回 404

### Requirement: 处理 QQ 绑定事件

`FRIEND_ADD` SHALL 读取 `d.openid` 与 `d.scene_param`；`C2C_MESSAGE_CREATE` SHALL 读取 `author.user_openid` 或 `author.id` 与正文中的 8 位绑定码。回调的 `X-Bot-Appid` SHALL 与生成绑定码的机器人一致；已绑定 SHALL 幂等返回；过期、跨机器人或不存在 SHALL 返回不可用；默认目标达到 50 个 SHALL 返回 Full。并发绑定 SHALL 通过 `status='pending' AND expires_at > now` 与机器人行锁保证幂等。事件处理失败 SHALL 只记日志，仍 ACK。

#### Scenario: 好友添加绑定

- **WHEN** 好友添加事件的 `scene_param` 是有效绑定码
- **THEN** 系统把 `openid` 绑定为机器人默认目标

#### Scenario: 重复绑定

- **WHEN** 已绑定的绑定码再次被使用
- **THEN** 系统幂等返回，不重复添加目标

#### Scenario: 默认目标已满

- **WHEN** 机器人默认目标已达到 50 个
- **THEN** 绑定失败并返回 Full，仍 ACK 回调

#### Scenario: 跨机器人绑定码

- **WHEN** 回调 AppID 与生成绑定码的机器人不一致
- **THEN** 绑定失败并返回不可用

### Requirement: 插件元数据与内置插件启停

`GET /api/plugins` SHALL 只要求登录；普通用户只看到自己通道的计数，超管看到全站计数；响应 SHALL 包含注册表插件与代码缺失的孤儿安装行，自定义插件不重复作为孤儿展示。`PATCH /api/admin/plugins/{id}` SHALL 拒绝 `custom-` 前缀，未安装返回 404，缺少 `enabled` 返回 400，成功后写 `plugin.enable`/`plugin.disable` 审计。

#### Scenario: 普通用户查看插件

- **WHEN** 普通用户请求插件列表
- **THEN** 计数只统计其本人通道

#### Scenario: 启停内置插件

- **WHEN** 超管 PATCH 已安装内置插件的 `enabled`
- **THEN** 系统更新状态并写审计

#### Scenario: 通过内置接口启停自定义插件

- **WHEN** 超管对 `custom-` 前缀插件调用该接口
- **THEN** 系统返回 400

### Requirement: 自定义插件管理

超管 SHALL 通过 `/api/admin/custom-plugins` 创建、修改与删除自定义插件；创建返回 201，修改与删除返回 200，删除返回 `{"ok":true}`。删除 SHALL 停用该 `hook_type` 下的通道但保留通道数据。创建或修改成功后 SHALL 热加载注册表；热加载失败只记日志，不回滚数据库。

#### Scenario: 删除自定义插件

- **WHEN** 超管删除自定义插件
- **THEN** 系统删除定义与安装行，并停用其通道

#### Scenario: 热加载失败

- **WHEN** 数据库提交成功但注册表重载失败
- **THEN** 管理请求仍成功，系统记录错误日志
