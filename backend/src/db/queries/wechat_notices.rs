use super::{Executor, MySql, WechatReminderContext};

/// 读取某个 target 对应的逻辑接收人、微信绑定与当前 provider。
pub async fn find_reminder_context<'e, E>(
    executor: E,
    delivery_leg_target_id: i64,
) -> Result<Option<WechatReminderContext>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, WechatReminderContext>(
        "SELECT d.owner_user_id, t.delivery_id, d.channel_id, t.recipient_id, \
         CASE WHEN l.provider = 'wechat_ilink' THEN t.recipient_binding_id \
              ELSE wb.id END AS recipient_binding_id, \
         l.provider AS target_provider \
         FROM delivery_leg_targets t \
         JOIN delivery_legs l ON l.id = t.delivery_leg_id \
         JOIN deliveries d ON d.id = t.delivery_id \
         LEFT JOIN channel_destinations cd \
           ON cd.channel_id = d.channel_id AND cd.provider = 'wechat_ilink' \
         LEFT JOIN recipient_bindings wb \
           ON wb.recipient_id = t.recipient_id \
          AND wb.delivery_account_id = cd.delivery_account_id \
          AND wb.provider = 'wechat_ilink' \
         WHERE t.id = ? AND t.target_kind = 'recipient' AND t.recipient_id IS NOT NULL \
           AND ((l.provider = 'wechat_ilink' AND t.recipient_binding_id IS NOT NULL) \
             OR (l.provider = 'qq' AND wb.id IS NOT NULL))",
    )
    .bind(delivery_leg_target_id)
    .fetch_optional(executor)
    .await
}
