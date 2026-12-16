# Proposal

## Why

当前服务只支持 QQ 推送，用户无法把同一条消息投递到微信，也无法在微信主动推送能力受限时选择可控的降级路径。接入微信 iLink 后，既需要支持单通道、主备和并行投递，也必须正面处理 `context_token` 无法冷启动获取且会过期的问题，避免把“已入队”误认为“已送达”。

## What Changes

- 新增微信 iLink/ClawBot 投递能力：二维码登录、长轮询收消息、绑定码绑定接收人、主动发送与登录失效识别。
- 引入逻辑接收人及 QQ/微信绑定；主备按接收人粒度切换，并行可共用或分别配置目标。
- 新增 `single`、`failover`、`parallel` 三种投递模式；QQ 群只支持单通道和并行。
- 新增 delivery、leg、target 三级投递记录，分别表达逻辑消息、provider/账号尝试和接收人结果。
- 微信 `context_token` 失效时按通道保留待补发消息，支持临近过期提醒、恢复确认和按需保活。
- 复用机器人控制台为“投递中心”，提供投递账号、接收人和 Webhook 通道管理。
- 迁移现有 `bot_profiles`、默认目标和通道绑定到通用投递账号与接收人模型。
- **BREAKING** 投递目标完全由通道配置决定；请求体出现 `openid`、`group_openid` 或 `wechat_user_id` 时返回 400，不再按请求体目标发送。
- **BREAKING** 升级需要维护窗口、旧队列排空、全库备份和冷回滚；切换后产生的新数据在回滚时丢失。
- 微信能力标记为实验性，不提供全局 feature flag；首版仅以单元测试和 mock 集成测试验收。

## Capabilities

### New Capabilities

- `wechat-ilink-delivery`: 微信 iLink 账号登录、接收人绑定、`context_token` 生命周期、待补发、提醒、发送与错误分类。

### Modified Capabilities

- `bot-channel-admin`: 机器人配置扩展为投递账号、逻辑接收人、通道目标与三种投递模式的管理。
- `webhook-ingestion`: 目标解析改为完全读取通道快照，并拒绝请求体中的平台目标字段。
- `push-queue`: 队列任务从单次 QQ 推送扩展为带 leg/target 状态的逻辑 delivery，并保留按投递账号分片与频控。
- `qq-delivery`: QQ 发送成为 provider leg，保留账号级令牌与频控，支持失败接收人参与主备。
- `data-retention`: 新增 delivery 明细、通知、待补发和短时会话的保留与脱敏规则。

## Impact

- 后端：Webhook 解析、管理 API、数据库模型与迁移、队列、worker、推送执行、QQ 客户端、运行期设置、健康检查、告警与统计。
- 前端：`/bots` 改为投递中心，新增微信扫码登录、接收人绑定、通道模式配置、delivery 时间线与实验性说明。
- 数据：新建投递账号、接收人绑定、通道目标、delivery/leg/target、通知、微信待补发和登录/绑定会话表；旧表在迁移窗口内保留用于回滚。
- 接口：新增投递账号、接收人、绑定会话和微信登录接口；Webhook 请求体目标字段成为破坏性变更。
- 运维：微信长轮询需要独立 HTTP 超时；拆分为 `worker` 模式时不运行 poller；新增站内与邮件告警。
- 测试与发布：覆盖 mock 协议、迁移演练、维护模式、队列排空、冷回滚和敏感信息检查；真实微信行为需上线后由用户验证。
