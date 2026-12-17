# Spec Delta

## MODIFIED Requirements

### Requirement: 投递数据去标识化

删除投递账号或接收人时，系统 SHALL 保留历史 delivery、leg、target 与兼容日志的统计价值，但清除或替换其中的微信 `user_id`、QQ `openid`、平台身份标识、token 和其他可直接识别字段；兼容日志不得保留旧机器人身份关联。去标识化 SHALL NOT 改变历史状态与时间。

#### Scenario: 删除接收人后的历史

- **WHEN** 用户删除接收人
- **THEN** 历史 target 不再保存该接收人的平台明文标识，但保留状态与耗时

#### Scenario: 删除账号后的历史

- **WHEN** 用户删除未被引用的投递账号
- **THEN** 历史 delivery 仍可查询，但账号凭据和外键引用被清空或去标识化

#### Scenario: 兼容日志不再依赖旧机器人

- **WHEN** 用户删除投递账号或接收人
- **THEN** 兼容日志只通过 delivery 关联去标识化，不再读取或保留旧机器人身份列
