## MODIFIED Requirements

### Requirement: 机器人管理
机器人页 MUST 支持新增、编辑、启停、删除与扫码绑定；新增 MUST 要求名称、AppID 与 AppSecret；编辑时 AppSecret 留空 MUST 表示不修改。删除确认 MUST 说明会同时删除关联通道且不可恢复。超级管理员查看机器人列表时，“所属用户”列 MUST 展示所属账号的用户名。默认接收方 MUST 展示为「默认群」「N 个默认用户」或「未设置」；AppID、API 域名与默认群 openid 等长文本 MUST 单行截断，并通过悬停提示展示完整值。

证据：`web/components/bots/bot-dialog.tsx`、`web/app/(console)/bots/page.tsx`、`web/components/bots/bots-card.tsx`。

#### Scenario: 新建校验
- **WHEN** 新建机器人缺少名称、AppID 或 AppSecret
- **THEN** 显示对应字段错误

#### Scenario: 删除机器人
- **WHEN** 点击删除
- **THEN** 确认框说明关联通道一并删除且不可恢复

#### Scenario: 所属用户展示
- **WHEN** 超级管理员查看机器人列表
- **THEN** “所属用户”列展示所属账号的用户名，而不是邮箱

#### Scenario: 默认接收方展示
- **WHEN** 机器人配置了默认群或默认用户
- **THEN** 列表显示「默认群」或「N 个默认用户」

#### Scenario: 长文本展示
- **WHEN** AppID、API 域名或默认群 openid 超出单元格宽度
- **THEN** 内容单行截断，悬停时展示完整值

### Requirement: 通道管理
通道页 MUST 支持创建、轮换、启停与删除；创建 MUST 选择已启用插件与机器人，仅 token-only 插件显示认证方式。创建或轮换成功 MUST 弹出一次性凭据框，展示 Webhook 地址、Token 与存在时的 Secret，并提示只显示一次。通道列表 MUST NOT 单独展示 Token 说明列；认证列 MUST 显示「签名」或「Token」，签名模式缺少密钥时 MUST 显示「签名（缺密钥）」。插件不可用时 MUST 在钩子类型旁显示「插件不可用」；长文本 MUST 单行截断并悬停展示完整值。超管查看通道列表时，“所属用户”列 MUST 展示用户名，邮箱 MUST 通过悬停提示查看。

证据：`web/components/bots/channel-result-dialog.tsx`、`web/components/bots/channel-dialog.tsx`、`web/components/bots/channels-card.tsx`、`web/app/(console)/bots/page.tsx`。

#### Scenario: 一次性凭据
- **WHEN** 创建或轮换成功
- **THEN** 展示凭据并提示令牌只显示这一次

#### Scenario: 轮换确认
- **WHEN** 点击轮换
- **THEN** 确认文案说明旧 Token 与签名密钥立即失效

#### Scenario: 通道所属用户
- **WHEN** 超级管理员查看通道列表
- **THEN** “所属用户”列展示用户名，悬停时展示邮箱

#### Scenario: 认证异常
- **WHEN** 通道使用签名模式但缺少签名密钥
- **THEN** 认证列显示「签名（缺密钥）」

#### Scenario: 插件不可用
- **WHEN** 通道的钩子类型在当前服务注册表中不存在
- **THEN** 钩子类型旁显示「插件不可用」

#### Scenario: Webhook 地址过长
- **WHEN** Webhook 地址超出单元格宽度
- **THEN** 地址单行截断，悬停时展示完整地址
