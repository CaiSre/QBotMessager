# Spec Delta

## MODIFIED Requirements

### Requirement: 机器人管理
机器人页 MUST 支持新增、编辑、启停、删除与扫码绑定；新增 MUST 要求名称、AppID 与 AppSecret；编辑时 AppSecret 留空 MUST 表示不修改。删除确认 MUST 说明会同时删除关联通道且不可恢复。超级管理员查看机器人列表时，“所属用户”列 MUST 展示所属账号的用户名。

证据：`web/components/bots/bot-dialog.tsx:84-185`、`web/app/(console)/bots/page.tsx:58-70`、`web/components/bots/bots-card.tsx:69-109`。

#### Scenario: 新建校验
- **WHEN** 新建机器人缺少名称、AppID 或 AppSecret
- **THEN** 显示对应字段错误

#### Scenario: 删除机器人
- **WHEN** 点击删除
- **THEN** 确认框说明关联通道一并删除且不可恢复

#### Scenario: 所属用户展示
- **WHEN** 超级管理员查看机器人列表
- **THEN** “所属用户”列展示所属账号的用户名，而不是邮箱
