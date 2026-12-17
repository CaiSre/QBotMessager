# Spec Delta

## MODIFIED Requirements

### Requirement: 通道列表、更新、轮换与删除

通道列表 SHALL 不返回明文 token，也不返回 legacy `bot_profile_id`；路径凭据插件 SHALL 以 `{token}` 占位符展示。`webhook_base` SHALL 只使用运行期 `public_base_url`，未配置时返回相对路径，不得信任请求 Host。PATCH SHALL 支持修改 `enabled`、投递模式、投递账号和目标，并在每次保存时重新校验归属与模式约束。轮换 SHALL 重新生成 token 并按插件逻辑轮换签名密钥。删除 SHALL 写审计。

#### Scenario: 未配置公开地址

- **WHEN** `public_base_url` 为空
- **THEN** Webhook 地址返回相对路径

#### Scenario: 切换到主备模式

- **WHEN** 用户把已有通道切换为 `failover` 但目标没有双边绑定
- **THEN** 系统拒绝更新并保留原配置

#### Scenario: 轮换凭据

- **WHEN** 管理员轮换通道
- **THEN** 系统生成新 token 与新签名密钥，并只在响应中返回一次

#### Scenario: 改绑机器人

- **WHEN** PATCH 把通道改绑到不属于当前用户的投递账号
- **THEN** 系统拒绝该操作

### Requirement: QQ 回调端点

`POST /qqbot/callback` SHALL 不经过登录鉴权，请求体上限 1 MiB；缺少 `X-Bot-Appid` 返回 400，非法 JSON 返回 400，未知或停用 AppID 返回 404。回调配置 SHALL 只从启用的 QQ 投递账号读取，不得回退旧机器人配置。`op` 不是 0 或 13 时 SHALL 直接 ACK；`op=13` 返回 `{plain_token, signature}`；`op=0` 必须带 `X-Signature-Ed25519` 与 `X-Signature-Timestamp`，签名错误返回 401。ACK 固定为 `{"op":12,"d":0}`。

#### Scenario: 回调验证

- **WHEN** 收到 `op=13` 请求
- **THEN** 系统使用匹配 QQ 投递账号的 AppSecret 返回 Ed25519 签名与 `plain_token`

#### Scenario: 签名错误

- **WHEN** `op=0` 请求的 Ed25519 签名不匹配
- **THEN** 系统返回 401

#### Scenario: 未知 AppID

- **WHEN** `X-Bot-Appid` 不匹配任何启用的 QQ 投递账号
- **THEN** 系统返回 404

### Requirement: QQ 绑定回调

`POST /qqbot/callback` 收到好友添加或私聊绑定码时，系统 SHALL 校验回调 AppID 与接收人绑定会话所属 QQ 投递账号一致，并把事件中的 `openid` 写入该会话指定的逻辑接收人。系统 SHALL NOT 回退旧机器人绑定会话或旧默认用户列表。已完成的绑定 SHALL 幂等返回；过期、跨账号或不存在 SHALL 返回不可用。事件处理失败 SHALL 只记日志并仍 ACK。

#### Scenario: 好友添加完成绑定

- **WHEN** 好友添加事件的 `scene_param` 对应有效 QQ 绑定码
- **THEN** 系统把事件 `openid` 绑定到会话指定的接收人

#### Scenario: 私聊发送绑定码

- **WHEN** QQ 私聊消息正文包含有效绑定码
- **THEN** 系统按消息发送者 `openid` 完成接收人绑定

#### Scenario: 跨账号绑定码

- **WHEN** 回调 AppID 与会话所属 QQ 账号不一致
- **THEN** 系统拒绝绑定并仍返回 ACK
