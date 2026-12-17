# Proposal

## Why

真实微信端已经完成验证，但控制台页面与文档仍保留「实验性」标识及「上线前需验证」类措辞，会让人误以为微信 iLink 尚未可用。需要清理这些阶段性标识与验证指引措辞，仅保留与微信投递机制相关的功能性提示。

## What Changes

- 移除前端所有「实验性」徽标、胶囊，以及「实验性能力」「需要真实微信端验证」「上线前验证」类文案；保留功能性提示（`context_token` 依赖私聊、登录失效账号不参与投递、`delivered_unconfirmed` 判读、请求体目标字段返回 400 等）。
- 「微信投递测试与验证指引」弹窗保留并改名「微信投递使用指引」，入口按钮同步改名；去掉标题与描述中的实验性、验证措辞。
- 文档同步：`README.md` 特性列表、升级与回滚、已知限制去掉实验性定位与验证清单，改为功能性或运维说明；`web/README.md` 删除实验性验证章节，将 `context_token` 冷启动约束与 `waiting_token` 说明并入投递中心与投递记录章节。
- 不修改后端代码、API、数据库、配置项、CI 与既有规格要求。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

无。本次仅清理界面文案与文档，不改变任何规格级行为；在 `.openspec.yaml` 中设置 `skip_specs: true`。

## Impact

- 前端：`web/app/(console)/bots/page.tsx`、`web/app/(console)/debug/page.tsx`，以及 `web/components/bots/` 下的账号、通道、扫码登录与微信指引弹窗组件。
- 文档：`README.md`、`web/README.md`。
- 无后端、接口、数据模型与运行时配置影响。