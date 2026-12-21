# Spec Delta

## ADDED Requirements

### Requirement: OAuth2 提供方弹窗回调地址预告

所有者打开新增或编辑 OAuth2 提供方弹窗时，界面 SHALL 在「标识」字段之后、显示名称与 Client ID 之前展示只读「回调地址」展示块与复制操作，地址为 `{public_base_url 去除尾部斜杠}/api/auth/oauth/{key}/callback`；新增时随标识输入实时更新，编辑时标识禁用且地址固定。

#### Scenario: 新增提供方展示回调地址

- **WHEN** 所有者打开新增提供方弹窗，`public_base_url` 为 `https://messager.example.com/`，且标识输入 `github`
- **THEN** 弹窗在标识字段之后、显示名称与 Client ID 之前显示 `https://messager.example.com/api/auth/oauth/github/callback`，并提供一键复制

#### Scenario: 标识输入实时更新回调地址

- **WHEN** 所有者在新增弹窗中把标识从 `github` 改为 `gitlab`
- **THEN** 回调地址实时变为 `{public_base_url}/api/auth/oauth/gitlab/callback`

#### Scenario: 编辑提供方展示固定回调地址

- **WHEN** 所有者打开编辑提供方弹窗
- **THEN** 标识字段禁用，弹窗在标识下方展示该提供方固定标识对应的完整回调地址并可复制

### Requirement: 回调地址标识校验提示

标识为空时，弹窗回调地址块 SHALL 显示占位「填写标识后生成回调地址」并禁用复制；标识含 `[a-z0-9_-]` 以外字符时 SHALL 实时提示「标识只能包含小写字母、数字、- 与 _」，超过 64 字符时 SHALL 实时提示「标识最多 64 个字符」，且不自动改写用户输入；标识唯一性不在前端预检查，由保存时后端冲突提示处理。

#### Scenario: 标识为空

- **WHEN** 新增弹窗的标识输入为空
- **THEN** 回调地址块显示「填写标识后生成回调地址」，复制操作禁用

#### Scenario: 标识含非法字符

- **WHEN** 标识输入包含大写字母、空格或 `/` 等非法字符
- **THEN** 界面实时提示「标识只能包含小写字母、数字、- 与 _」，输入内容保持原样不被自动改写

#### Scenario: 标识超长

- **WHEN** 标识输入超过 64 个字符
- **THEN** 界面实时提示「标识最多 64 个字符」，输入内容保持原样

### Requirement: 回调地址统一来源与未配置公开地址提示

OAuth2 提供方列表与弹窗的回调地址 SHALL 统一以运行期设置 `public_base_url`（去除尾部斜杠）拼接，而非浏览器当前 origin；`public_base_url` 为空时 SHALL NOT 展示回调地址，改为显示「尚未配置对外访问地址，请先在「系统设置 → 站点与访问」中填写「对外访问地址」」并提供指向 `/settings#site` 的链接、禁用复制，但不阻断保存提供方；设置数据加载期间 SHALL 显示占位，不闪现未配置提示。

#### Scenario: 公开地址与浏览器地址不同

- **WHEN** 所有者通过 `https://internal.example.com` 访问控制台，而系统设置 `public_base_url` 为 `https://messager.example.com/`，提供方标识为 `github`
- **THEN** 列表与弹窗均显示 `https://messager.example.com/api/auth/oauth/github/callback`，与后端授权跳转使用的 `redirect_uri` 一致且无双斜杠

#### Scenario: 未配置公开地址

- **WHEN** 系统设置 `public_base_url` 为空
- **THEN** 提供方列表与弹窗不显示回调地址，改为显示未配置提示与指向 `/settings#site` 的链接，复制禁用，但新增与编辑提供方仍可保存

#### Scenario: 设置数据加载中

- **WHEN** 安全页已加载提供方列表但 `/api/admin/settings` 尚未返回
- **THEN** 回调地址区域显示加载占位，不显示未配置提示

### Requirement: 提供方弹窗引导文案与列表描述

回调地址展示块下方 SHALL 显示「请先将回调地址填入提供方后台，再回填 Client ID 与 Client Secret」；提供方列表卡片描述 SHALL 为「采用授权码模式；新增或编辑提供方时可直接复制回调地址填入平台后台」；GitHub 预设开关的位置与行为 SHALL 保持不变。

#### Scenario: 弹窗引导文案

- **WHEN** 所有者打开新增或编辑提供方弹窗且回调地址可用或加载中
- **THEN** 回调地址块下方显示「请先将回调地址填入提供方后台，再回填 Client ID 与 Client Secret」

#### Scenario: 列表卡片描述与 GitHub 预设

- **WHEN** 所有者查看安全页的 OAuth2 提供方管理区
- **THEN** 卡片描述显示「采用授权码模式；新增或编辑提供方时可直接复制回调地址填入平台后台」，新增弹窗中的 GitHub 预设开关保持原有位置与行为