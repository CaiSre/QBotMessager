# 9.8 staging 验收记录

- **环境**：Aliyun staging，使用生产库 `qbotmessager` 的一致性备份恢复到独立库 `qbotmessager_staging_20261215_175501`。
- **生产备份**：`qbotmessager-production-restore-20261215T175514Z.sql.gz`，备份耗时约 1 秒。
- **旧版本启动**：使用 `ghcr.io/caisre/qbotmessager:latest` 启动并排空旧队列；`Pending=0`、`Running=0`，启动日志显示清理 1 条终态任务。
- **新版迁移**：启动新版本后完成自动迁移与 legacy 回填；`delivery_accounts=1`、`qq_accounts=1`、`recipients=1`、`recipient_bindings=1`、`channel_destinations=5`、`channel_targets=5`、`push_logs=407`，其中 `delivery_account_id` 关联数为 407。
- **维护模式**：`/healthz`、`/readyz`、`GET /login` 返回 200；`POST /api/auth/logout` 与 `POST /webhook/github` 返回 503；日志确认微信 poller 未启动。
- **QQ mock 回归**：将 staging QQ host 指向自签 HTTPS mock 后提交 webhook，返回 200；`delivery=2`、`leg=succeeded`、`target=delivered`。
- **微信 mock 回归**：创建 staging-only 微信账号、接收人与绑定后提交 webhook，返回 200；`delivery=3`、`leg=succeeded`、`target=delivered_unconfirmed`，poller 启动 1 个账号。
- **冷回滚**：停止新实例，恢复升级前生产备份并回退旧二进制；回滚后迁移数为 15，`bot_profiles=1`、`channels=5`、`push_logs=407`，队列 `Pending=0`、`Running=0`，`/healthz` 与 `/readyz` 返回 200。
- **备注**：首次 QQ mock 请求因自签证书被同时当作 CA 导致 TLS 校验失败；改为独立 CA + 叶子证书后重测通过。所有改动仅在 staging 数据库与 staging 目录完成，未写生产库。
