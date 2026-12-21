# Spec Delta

## MODIFIED Requirements

### Requirement: 插件元数据与内置插件启停

`GET /api/plugins` SHALL 只要求登录；普通用户只看到自己通道的计数，管理员与所有者看到全站计数；响应 SHALL 包含注册表插件与代码缺失的孤儿安装行，自定义插件不重复作为孤儿展示。`PATCH /api/admin/plugins/{id}` SHALL 允许管理员与所有者访问，拒绝 `custom-` 前缀，未安装返回 404，缺少 `enabled` 返回 400，成功后写 `plugin.enable`/`plugin.disable` 审计。

#### Scenario: 普通用户查看插件

- **WHEN** 普通用户请求插件列表
- **THEN** 计数只统计其本人通道

#### Scenario: 管理员查看插件

- **WHEN** 管理员或所有者请求插件列表
- **THEN** 计数统计全站通道

#### Scenario: 启停内置插件

- **WHEN** 管理员或所有者 PATCH 已安装内置插件的 `enabled`
- **THEN** 系统更新状态并写审计

#### Scenario: 通过内置接口启停自定义插件

- **WHEN** 管理员或所有者对 `custom-` 前缀插件调用该接口
- **THEN** 系统返回 400

### Requirement: 自定义插件管理

管理员与所有者 SHALL 通过 `/api/admin/custom-plugins` 创建、修改与删除自定义插件；创建返回 201，修改与删除返回 200，删除返回 `{"ok":true}`。删除 SHALL 停用该 `hook_type` 下的通道但保留通道数据。创建或修改成功后 SHALL 热加载注册表；热加载失败只记日志，不回滚数据库。

#### Scenario: 删除自定义插件

- **WHEN** 管理员或所有者删除自定义插件
- **THEN** 系统删除定义与安装行，并停用其通道

#### Scenario: 热加载失败

- **WHEN** 数据库提交成功但注册表重载失败
- **THEN** 管理请求仍成功，系统记录错误日志

### Requirement: 投递账号管理

系统 SHALL 支持由投递账号所有者、`admin` 或 `owner` 角色创建、列出、更新、停用和删除 QQ/微信投递账号。账号 SHALL 归属单一用户，名称在同一所有者内唯一；敏感凭据 SHALL 加密保存且列表只返回掩码或存在性标记。

#### Scenario: 创建 QQ 投递账号

- **WHEN** 投递账号所有者提交合法名称、QQ AppID、AppSecret 和允许的 QQ 主机
- **THEN** 系统创建投递账号与 QQ 账号并返回 201

#### Scenario: 账号列表隔离

- **WHEN** 普通用户请求投递账号列表
- **THEN** 系统只返回该用户拥有的账号

#### Scenario: 管理员查看全站账号

- **WHEN** 管理员或所有者请求投递账号列表
- **THEN** 系统返回全部用户的投递账号

#### Scenario: AppID 冲突

- **WHEN** 同一所有者已存在相同 QQ AppID 的账号
- **THEN** 系统返回 409
