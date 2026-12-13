//! Webhook 接收端点（`/webhook`）。
//!
//! 端点清单：
//! - `POST /webhook/{plugin_id}` —— 路径凭据不在 URL 的插件
//! - `POST /webhook/{plugin_id}/{token}` —— 路径凭据插件（GitHub、自定义插件）
//!
//! 插件注册表决定路由形态、鉴权、验签、响应体与投递 ID。自定义插件以
//! `custom-{slug}` 作为普通 `plugin_id` 走同一路径：凭据位于路径第二段，
//! 是否启用由 `plugins` 表与自定义插件定义共同决定。
//! 本模块只保留通用流程：令牌提取、通道查找、读体、目标解析、入队与同步降级。

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use actix_web::http::StatusCode;
use actix_web::http::header::{AUTHORIZATION, CONTENT_LENGTH};
use actix_web::{HttpRequest, HttpResponse, web};
use chrono::Utc;
use dashmap::DashMap;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::adapters::AdapterError;
use crate::config::AppMode;
use crate::crypto::{decrypt_secret, hash_token};
use crate::db::models::BotProfile;
use crate::db::queries;
use crate::error::AppError;
use crate::markdown::{strip_html, truncate};
use crate::plugins::{self, HookPlugin, Inbound, QueueFullPolicy};
use crate::renderer::{MSG_TYPE_MARKDOWN, QqPayload, render_qq_with_limits};
use crate::services::push::{PushJob, execute_push};
use crate::services::qq::QqTarget;
use crate::services::queue::{QueueError, dedupe_key};
use crate::state::AppState;

/// 默认目标数量上限。
const MAX_FANOUT: usize = 50;
/// Webhook 凭据头。
const WEBHOOK_TOKEN_HEADER: &str = "X-Webhook-Token";
/// 推送调试标记头：存在时来源标注固定为「推送调试」。
const DEBUG_PUSH_HEADER: &str = "X-QBot-Debug";
/// 推送调试的来源标注。
const DEBUG_PUSH_SOURCE: &str = "推送调试";

/// 注册 Webhook 路由。
pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/webhook")
            .route("/{plugin_id}/{token}", web::post().to(receive_with_token))
            .route("/{plugin_id}", web::post().to(receive_without_token)),
    );
}

// --------------------------------------------------------------------- 处理器

/// `POST /webhook/{plugin_id}`
async fn receive_without_token(
    path: web::Path<String>,
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Payload,
) -> Result<HttpResponse, AppError> {
    let plugin_id = path.into_inner();
    receive(&req, &state, body, &plugin_id, None).await
}

/// `POST /webhook/{plugin_id}/{token}`
async fn receive_with_token(
    path: web::Path<(String, String)>,
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Payload,
) -> Result<HttpResponse, AppError> {
    let (plugin_id, token) = path.into_inner();
    receive(&req, &state, body, &plugin_id, Some(&token)).await
}

// ------------------------------------------------------------------ 核心流程

/// 内部错误统一映射为插件响应形状；固定文案，不泄露数据库等内部细节。
fn internal_error(plugin: &dyn HookPlugin) -> HttpResponse {
    plugin.respond(
        StatusCode::INTERNAL_SERVER_ERROR,
        500,
        "服务内部错误，请稍后重试",
    )
}

/// Webhook 主流程；`path_token` 仅路径凭据插件提供。
async fn receive(
    req: &HttpRequest,
    state: &AppState,
    body: web::Payload,
    plugin_id: &str,
    path_token: Option<&str>,
) -> Result<HttpResponse, AppError> {
    let Some(plugin) = plugins::registry().get(plugin_id) else {
        return Ok(plugins::unknown_plugin_response());
    };
    let meta = plugin.meta();

    if meta.token_in_path {
        let present = path_token
            .map(str::trim)
            .is_some_and(|token| !token.is_empty());
        if !present {
            return Ok(plugin.respond(
                StatusCode::NOT_FOUND,
                404,
                meta.path_hint.as_deref().unwrap_or("缺少 webhook token"),
            ));
        }
    } else if path_token.is_some() && !plugin.accepts_path_token() {
        return Ok(plugin.respond(StatusCode::NOT_FOUND, 404, "该插件不接受路径凭据"));
    }

    let enabled = match queries::plugins::is_enabled(&state.pool, &meta.id).await {
        Ok(enabled) => enabled,
        Err(err) => {
            tracing::error!(error = %err, plugin_id, "查询插件启停状态失败");
            return Ok(internal_error(plugin.as_ref()));
        }
    };
    if !enabled {
        return Ok(plugin.respond(StatusCode::NOT_FOUND, 404, "插件未启用"));
    }

    let settings = state.settings().clone();

    // 鉴权先于读体：缺乏凭据的请求在消耗内存读体之前就被拒绝；
    // GitHub 的签名校验依赖原始请求体，仍保持在读体之后。
    let token = extract_token(req, path_token, settings.webhook_allow_query_token());
    if token.is_empty() {
        return Ok(plugin.respond(StatusCode::UNAUTHORIZED, 401, "缺少 webhook token"));
    }

    let channel = match queries::channels::find_enabled_for_hook_type(
        &state.pool,
        &meta.id,
        &hash_token(&token),
    )
    .await
    {
        Ok(Some(channel)) => channel,
        Ok(None) => {
            return Ok(plugin.respond(StatusCode::UNAUTHORIZED, 401, "token 无效或通道已停用"));
        }
        Err(err) => {
            tracing::error!(error = %err, plugin_id, "查询 webhook 通道失败");
            return Ok(internal_error(plugin.as_ref()));
        }
    };

    // 先看 Content-Length，避免把明显超限的请求体读进内存。
    let limit = plugin.body_limit(&settings);
    if let Some(declared) = req
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        && declared.bytes().all(|byte| byte.is_ascii_digit())
        && declared
            .parse::<u64>()
            .is_ok_and(|length| length > limit as u64)
    {
        return Ok(plugin.respond(StatusCode::PAYLOAD_TOO_LARGE, 413, "请求体过大"));
    }

    let raw = match body.to_bytes_limited(limit).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => {
            return Ok(plugin.respond(StatusCode::BAD_REQUEST, 400, "请求体读取失败"));
        }
        Err(_) => {
            return Ok(plugin.respond(StatusCode::PAYLOAD_TOO_LARGE, 413, "请求体过大"));
        }
    };

    let inbound = Inbound {
        req,
        raw: &raw,
        channel: &channel,
        path_token,
        settings: &settings,
        secret_key: state.config.app_secret_key.as_deref(),
    };
    if let Err(reject) = plugin.verify(&inbound) {
        return Ok(plugin.respond(reject.status, reject.errcode, &reject.message));
    }

    let payload: Value = if raw.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&raw) {
            Ok(payload) => payload,
            Err(_) => {
                return Ok(plugin.respond(StatusCode::BAD_REQUEST, 400, "请求体不是合法 JSON"));
            }
        }
    };

    // 投递 ID 由插件统一给出：GitHub 读请求头，钉钉/企业微信/飞书读消息体。
    // 同一份 ID 既用于防重放，也用于队列与同步降级的幂等。
    let delivery = plugin.delivery_id(&inbound, &payload);
    let replay_guard = plugin.replay_guard(&inbound);

    // 投递 ID 可能来自未被签名覆盖的请求头，缺失时不能静默放行，否则删头即可重放。
    if replay_guard && delivery.is_none() {
        return Ok(plugin.respond(StatusCode::BAD_REQUEST, 400, "缺少投递 ID，无法防重放"));
    }

    // 防重放：并发重投在真正开始处理前就被挡住，但记录只在处理后写入，
    // 处理失败的投递不占位，提供方 redeliver 不会因此被误判为重复。
    let delivery_key = if replay_guard {
        delivery.as_ref().map(|id| (channel.id, id.clone()))
    } else {
        None
    };
    if let Some(key) = delivery_key.as_ref()
        && is_replayed_delivery(key, Instant::now())
    {
        // 重复投递按成功确认：不需要提供方重试，也不应在其配置页显示失败。
        return Ok(plugin.respond(StatusCode::OK, 0, "重复投递，已忽略"));
    }

    let bot = match queries::bots::find_enabled_by_id(&state.pool, channel.bot_profile_id).await {
        Ok(Some(bot)) => bot,
        Ok(None) => {
            return Ok(plugin.respond(StatusCode::BAD_GATEWAY, 502, "机器人配置不可用"));
        }
        Err(err) => {
            tracing::error!(error = %err, bot_id = channel.bot_profile_id, "查询机器人配置失败");
            return Ok(internal_error(plugin.as_ref()));
        }
    };

    let event = plugin.event(req).unwrap_or_default();
    let message = match plugin.parse(&payload, &event) {
        Ok(message) => message,
        Err(AdapterError::Ignored(reason)) => {
            // 未订阅的事件按成功确认，避免钩子判定投递失败并重试。
            remember_delivery(delivery_key, Instant::now());
            return Ok(plugin.respond(StatusCode::OK, 0, reason.0.as_str()));
        }
        Err(AdapterError::Payload(reason)) => {
            return Ok(plugin.respond(StatusCode::BAD_REQUEST, 400, reason.0.as_str()));
        }
    };

    let targets = resolve_targets(&payload, &bot, plugin.body_targets());
    if targets.is_empty() {
        return Ok(plugin.respond(
            StatusCode::BAD_REQUEST,
            400,
            "未指定推送目标且机器人未配置默认目标",
        ));
    }

    if decrypt_secret(&bot.qq_app_secret, state.config.app_secret_key.as_deref()).is_err() {
        return Ok(plugin.respond(
            StatusCode::BAD_GATEWAY,
            502,
            "机器人密钥无法解密，请检查 APP_SECRET_KEY",
        ));
    }

    let request_id = Uuid::new_v4().simple().to_string();
    let push_source = if req.headers().contains_key(DEBUG_PUSH_HEADER) {
        DEBUG_PUSH_SOURCE.to_string()
    } else {
        channel.push_source.clone()
    };
    let markdown_max_len = settings.markdown_max_len();
    let text_max_len = settings.text_max_len();
    let qq_payload = render_qq_with_limits(&message, markdown_max_len, text_max_len);
    let qq_payload = with_push_source(qq_payload, &push_source, markdown_max_len, text_max_len);
    let source_msgtype = if message.source_msgtype.is_empty() {
        "unknown".to_string()
    } else {
        message.source_msgtype.clone()
    };
    let job = PushJob {
        request_id: request_id.clone(),
        hook_type: channel.hook_type.clone(),
        push_source,
        channel_id: Some(channel.id),
        bot_id: bot.id,
        owner_user_id: bot.owner_user_id,
        bot_host: bot.qq_host.clone(),
        bot_appid: bot.qq_appid.clone(),
        app_secret_cipher: bot.qq_app_secret.clone(),
        source_msgtype,
        msg_type: qq_payload.msg_type,
        content: qq_payload.content,
        markdown: qq_payload.markdown,
        targets,
        enqueued_at: Utc::now().timestamp(),
    };

    if let Some(queue) = state.queue.as_ref() {
        // 通道并入去重键：同一条钩子投递可配置到多个通道，各通道独立计数。
        let job_id = dedupe_key(&meta.id, channel.id, delivery.as_deref(), &request_id);
        match queue.enqueue(job.clone(), &job_id).await {
            Ok(false) => {
                remember_delivery(delivery_key, Instant::now());
                return Ok(plugin.respond(StatusCode::OK, 0, "重复投递，已忽略"));
            }
            Ok(true) => {
                return Ok(plugin.respond(StatusCode::OK, 0, "ok"));
            }
            Err(QueueError::Full(_) | QueueError::OwnerFull(_)) => {
                tracing::warn!(
                    plugin_id,
                    request_id = %request_id,
                    "推送队列积压，拒绝入队"
                );
                // 不重试的插件在 all 模式下改走同步发送，避免事件丢失；
                // 拆分模式不满足该条件，随后统一返回 503。
                if meta.queue_full == QueueFullPolicy::Reject503 {
                    return Ok(plugin.respond(
                        StatusCode::SERVICE_UNAVAILABLE,
                        503,
                        "推送队列繁忙，请稍后重试",
                    ));
                }
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    plugin_id,
                    request_id = %request_id,
                    "推送队列不可用，准备回退（仅 all 模式会同步发送）"
                );
            }
        }
    }

    // 拆分部署（web/worker）下 HTTP 与 worker 分属不同进程，各自持有独立的
    // 进程内 QQ 限流器；若 Web 进程在此同步发送，会绕过 worker 分片内的频控，
    // 同一机器人可能超出 QQ 限速。因此只有单进程 all 模式允许同步回退。
    // 拆分模式在队列满/不可用时返回 503：钉钉/企业微信等会重投，但 GitHub
    // 不会自动重投（见 services::queue 模块头与 plugins 的 SyncFallback 定义），
    // 该事件需人工 redeliver。这是「宁可 503、不绕过跨进程频控」的取舍。
    if state.config.app_mode != AppMode::All {
        tracing::warn!(
            plugin_id,
            request_id = %request_id,
            "拆分模式不支持同步回退，队列不可用时返回 503"
        );
        return Ok(plugin.respond(
            StatusCode::SERVICE_UNAVAILABLE,
            503,
            "推送队列繁忙，请稍后重试",
        ));
    }

    // 未配置队列（或队列不可用）时同步发送。同步路径的 request_id 每请求都新生成，
    // 目标级 `request_id:target` 守卫无法识别同一 delivery 的重投；这里先用
    // `channel_id + delivery_id` 在数据库抢占投递权，保证并发/重投只发送一次。
    let delivery_claim = match delivery.as_deref() {
        Some(delivery_id) => match state
            .sent_guard
            .claim_delivery(channel.id, delivery_id)
            .await
        {
            Ok(Some(claim)) => Some(claim),
            Ok(None) => {
                remember_delivery(delivery_key, Instant::now());
                return Ok(plugin.respond(StatusCode::OK, 0, "重复投递，已忽略"));
            }
            // 数据库不可用时无法保证投递级幂等；降级发送本身已是异常路径，
            // 记录日志后继续，宁可重发也不丢消息。
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    request_id = %request_id,
                    "同步降级的投递幂等占位失败"
                );
                None
            }
        },
        None => None,
    };

    let limiter = state.limiters.get(&job.qq_account_key(&settings));
    let outcome = execute_push(
        &state.pool,
        &job,
        &settings,
        &state.qq,
        &limiter,
        Some(&state.sent_guard),
    )
    .await;
    let failures = outcome.failed();
    if failures.is_empty() {
        remember_delivery(delivery_key, Instant::now());
        return Ok(plugin.respond(StatusCode::OK, 0, "ok"));
    }
    // 发送失败时释放占位，让提供方重投后可以再次处理。
    //
    // 取舍：重投会拿到新的 request_id，目标级守卫无法识别上一轮已成功的目标，
    // 因此部分失败后重投可能把已成功目标再发一次；这是同步降级「至少一次」
    // 的固有边界，优先保证失败目标不丢。
    if let Some(claim) = delivery_claim.as_ref()
        && let Err(err) = state.sent_guard.release_delivery(claim).await
    {
        tracing::warn!(error = %err, request_id = %request_id, "释放同步投递占位失败");
    }
    // 具体失败原因只进日志与 push_logs（execute_push 已落库），对外固定文案。
    tracing::warn!(failures = ?failures, request_id = %request_id, "同步推送存在失败");
    let message = if failures.len() == outcome.errors.len() {
        "推送失败，请稍后重试"
    } else {
        "部分目标推送失败"
    };
    Ok(plugin.respond(StatusCode::BAD_GATEWAY, 502, message))
}

// ------------------------------------------------------------------ 辅助函数

/// 在转换后的消息头部标注推送来源：Markdown 用引用行，纯文本用普通一行。
fn with_push_source(
    payload: QqPayload,
    push_source: &str,
    markdown_max_len: usize,
    text_max_len: usize,
) -> QqPayload {
    // 来源为用户自填，压平换行避免破坏头部结构；标签与正文一样要剥离，
    // 否则 <@!everyone> 之类的标记会绕过正文清洗进入消息头。
    let source = push_source.replace(['\r', '\n'], " ");
    let source = strip_html(source.trim());
    let source = source.trim();
    if source.is_empty() {
        return payload;
    }
    if payload.msg_type == MSG_TYPE_MARKDOWN {
        let body = payload.markdown.as_deref().unwrap_or_default();
        let markdown = truncate(
            &format!("> 「消息来源」{source}\n\n{body}"),
            Some(markdown_max_len),
        );
        return QqPayload {
            markdown: Some(markdown),
            ..payload
        };
    }
    QqPayload {
        content: truncate(
            &format!("「消息来源」{source}\n{}", payload.content),
            Some(text_max_len),
        ),
        ..payload
    }
}

/// 提取 webhook token：路径 > `X-Webhook-Token` > Bearer > （可选）查询参数。
fn extract_token(req: &HttpRequest, path_token: Option<&str>, allow_query: bool) -> String {
    let token = path_token.unwrap_or("").trim();
    if !token.is_empty() {
        return token.to_string();
    }

    let header_token = req
        .headers()
        .get(WEBHOOK_TOKEN_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !header_token.is_empty() {
        return header_token.to_string();
    }

    let authorization = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let (scheme, credentials) = authorization.split_once(' ').unwrap_or((authorization, ""));
    if scheme.eq_ignore_ascii_case("bearer") {
        let bearer = credentials.trim();
        if !bearer.is_empty() {
            return bearer.to_string();
        }
    }

    if allow_query
        && let Some((_, value)) = url::form_urlencoded::parse(req.query_string().as_bytes())
            .find(|(key, _)| key == "token")
    {
        return value.into_owned();
    }
    String::new()
}

/// 请求体优先，缺省使用机器人的默认目标。
///
/// `body_targets` 为 false 的插件（自定义插件）不读请求体字段：它的回调来自
/// 第三方，同名 `openid` 只是巧合，误读会把消息静默发到错误目标。
fn resolve_targets(payload: &Value, bot: &BotProfile, body_targets: bool) -> Vec<QqTarget> {
    if body_targets && let Some(object) = payload.as_object() {
        let group_openid = object
            .get("group_openid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !group_openid.is_empty() {
            return if crate::services::qq::is_valid_target(group_openid) {
                vec![QqTarget::group(group_openid)]
            } else {
                Vec::new()
            };
        }
        let openid = object
            .get("openid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !openid.is_empty() {
            return if crate::services::qq::is_valid_target(openid) {
                vec![QqTarget::user(openid)]
            } else {
                Vec::new()
            };
        }
    }

    let group_default = bot.default_group_openid.as_deref().unwrap_or("").trim();
    if !group_default.is_empty() {
        return if crate::services::qq::is_valid_target(group_default) {
            vec![QqTarget::group(group_default)]
        } else {
            Vec::new()
        };
    }
    bot.default_openids
        .as_array()
        .map(|items| {
            items
                .iter()
                .take(MAX_FANOUT)
                .filter_map(Value::as_str)
                .filter(|openid| crate::services::qq::is_valid_target(openid))
                .map(QqTarget::user)
                .collect()
        })
        .unwrap_or_default()
}

/// 防重放窗口；窗口内同一条投递只会被处理一次。
const REPLAY_WINDOW: Duration = Duration::from_secs(3600);
/// 防重放表的容量上限；超限时按最早记录淘汰，避免窗口内高流量无限增长。
const MAX_DELIVERIES: usize = 4096;

/// 投递 GUID 的进程内防重放记录。
///
/// 记录仅存在于进程内存：重启后失效，是可接受的折衷——GitHub 官方确认
/// redeliver 才会复用 GUID，重放攻击不得不用同签名重发旧 GUID，
/// 签名校验已通过后的窗口内拒绝足够拦截绝大多数回放。
/// key 为（通道, delivery GUID）二元组：同一事件配置到多个通道时，
/// 每个通道各自独立处理，不能被第一个通道的记录误伤。
fn deliveries() -> &'static DashMap<(i64, String), Instant> {
    static DELIVERIES: OnceLock<DashMap<(i64, String), Instant>> = OnceLock::new();
    DELIVERIES.get_or_init(DashMap::new)
}

/// 该投递在窗口内是否已经成功处理过；不写入记录。
///
/// 投递 ID 由插件 [`HookPlugin::delivery_id`] 统一给出。入队成功的异步路径不写
/// 记录，去重由 `jobs.idempotency_key` 承担：同一投递的唯一键冲突返回已存在，
/// 失败终态被清理后可以重新入队。这里只给「队列判重」「事件未订阅」与同步降级
/// 路径占位；处理失败的投递不占位，提供方 redeliver 仍会被正常接收。
fn is_replayed_delivery(key: &(i64, String), now: Instant) -> bool {
    deliveries()
        .get(key)
        .is_some_and(|seen_at| now.duration_since(*seen_at) < REPLAY_WINDOW)
}

/// 记录一条已成功处理的投递；没有投递 ID 时什么也不做。
fn remember_delivery(key: Option<(i64, String)>, now: Instant) {
    let Some(key) = key else {
        return;
    };
    remember_delivery_key(key, now);
}

/// 记录一条已成功处理的投递；超容量时先清过期项，仍超限则淘汰最早记录。
fn remember_delivery_key(key: (i64, String), now: Instant) {
    let map = deliveries();
    map.insert(key, now);
    prune_deliveries(map, now);
}

/// 把记录数压到容量上限内：先清窗口外的过期项，仍超限再按最早记录淘汰。
fn prune_deliveries(map: &DashMap<(i64, String), Instant>, now: Instant) {
    if map.len() <= MAX_DELIVERIES {
        return;
    }
    let expired: Vec<(i64, String)> = map
        .iter()
        .filter(|entry| now.duration_since(*entry.value()) >= REPLAY_WINDOW)
        .map(|entry| entry.key().clone())
        .collect();
    for key in expired {
        map.remove(&key);
    }
    // 窗口内投递量仍超过容量时按最早记录淘汰，保证内存有硬上限。
    while map.len() > MAX_DELIVERIES {
        let oldest = map
            .iter()
            .min_by_key(|entry| *entry.value())
            .map(|entry| entry.key().clone());
        match oldest {
            Some(key) => {
                map.remove(&key);
            }
            None => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_source_strips_tags() {
        let payload = QqPayload {
            msg_type: crate::renderer::MSG_TYPE_TEXT,
            content: "正文".to_string(),
            markdown: None,
        };
        // 来源只剩标记时不能产出空头部。
        let out = with_push_source(payload.clone(), "<@!everyone>", 100, 100);
        assert_eq!(out.content, "正文");
        let out = with_push_source(payload, "<b>来源</b>", 100, 100);
        assert_eq!(out.content, "「消息来源」来源\n正文");
    }

    // 投递表是进程级静态状态，多个用例并发操作会互相淘汰记录，因此合并成一个用例。
    #[test]
    fn replay_records_are_scoped_and_capped() {
        let now = Instant::now();
        let key = (7_100_i64, "delivery-a".to_string());
        assert!(!is_replayed_delivery(&key, now));
        // 没有投递 ID 的请求不写入任何记录。
        remember_delivery(None, now);
        assert!(!is_replayed_delivery(&key, now));
        remember_delivery(Some(key.clone()), now);
        assert!(is_replayed_delivery(&key, now));
        // 超出窗口后视为未处理，提供方重投可再次接收。
        assert!(!is_replayed_delivery(&key, now + REPLAY_WINDOW));
        // 同一投递 ID 落到不同通道互不影响。
        assert!(!is_replayed_delivery(&(7_101_i64, key.1.clone()), now));

        // 时间戳递增，保证「按最早记录淘汰」的顺序可预期。
        let last_index = MAX_DELIVERIES + 15;
        for index in 0..=last_index {
            remember_delivery_key(
                (7_102_i64, format!("d-{index}")),
                now + Duration::from_millis(index as u64),
            );
        }
        let total = deliveries().len();
        assert!(total <= MAX_DELIVERIES, "{total}");
        // 同一时刻查询：全部记录都还在窗口内（窗口 1 小时），能区分「已淘汰」与「已过期」。
        let probe = now + Duration::from_millis(last_index as u64);
        assert!(!is_replayed_delivery(
            &(7_102_i64, "d-0".to_string()),
            probe
        ));
        let latest = (7_102_i64, format!("d-{last_index}"));
        assert!(is_replayed_delivery(&latest, probe));
    }
}
