//! Webhook 接收端点（`/webhook`）。
//!
//! 端点清单：
//! - `POST /webhook/{plugin_id}` —— 路径凭据不在 URL 的插件
//! - `POST /webhook/{plugin_id}/{token}` —— 路径凭据插件（GitHub、兼容旧地址路径形态的自定义插件）
//!
//! 插件注册表决定路由形态、鉴权、验签、响应体与投递 ID。自定义插件以
//! `custom-{slug}` 作为普通 `plugin_id` 走同一路径：凭据通过 `X-Webhook-Token`
//! 等通用方式提取，旧地址的路径形态仍被接受但不再放行无密钥通道；是否启用由
//! `plugins` 表与自定义插件定义共同决定。
//! 本模块只保留通用流程：令牌提取、通道查找、读体、目标解析、入队与同步降级。

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use actix_web::http::StatusCode;
use actix_web::http::header::{AUTHORIZATION, CONTENT_LENGTH};
use actix_web::{HttpRequest, HttpResponse, web};
use dashmap::DashMap;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::adapters::AdapterError;
use crate::crypto::hash_token;
use crate::db::queries;
use crate::error::AppError;
use crate::markdown::{strip_html, truncate};
use crate::plugins::{self, HookPlugin, Inbound, QueueFullPolicy};
use crate::renderer::{MSG_TYPE_MARKDOWN, QqPayload, render_qq_with_limits};
use crate::services::delivery::job::RenderedLegContent;
use crate::services::delivery::submit::{
    DeliverySubmission, SubmitError, SubmitOutcome, submit_delivery,
};
use crate::state::AppState;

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
        StatusCode::SERVICE_UNAVAILABLE,
        503,
        "数据库繁忙，请稍后重试",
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
    } else if path_token.is_some() && !meta.accepts_path_token {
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
    if payload.as_object().is_some_and(|object| {
        ["openid", "group_openid", "wechat_user_id"]
            .into_iter()
            .any(|key| object.contains_key(key))
    }) {
        return Ok(plugin.respond(
            StatusCode::BAD_REQUEST,
            400,
            "请求体不能包含 openid、group_openid 或 wechat_user_id，投递目标必须由通道配置决定",
        ));
    }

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
    let submission = DeliverySubmission {
        channel_id: channel.id,
        request_id: request_id.clone(),
        provider_delivery_id: delivery.clone(),
        hook_type: channel.hook_type.clone(),
        push_source,
        source_msgtype,
        payload: Some(payload),
        content: RenderedLegContent::from(qq_payload),
        sync_fallback: meta.queue_full == QueueFullPolicy::SyncFallback,
    };

    match submit_delivery(state, submission).await {
        Ok(SubmitOutcome::Queued { .. }) => Ok(plugin.respond(StatusCode::OK, 0, "ok")),
        Ok(SubmitOutcome::Duplicate { .. }) => {
            remember_delivery(delivery_key, Instant::now());
            Ok(plugin.respond(StatusCode::OK, 0, "重复投递，已忽略"))
        }
        Ok(SubmitOutcome::SyncFinished {
            delivered,
            failed,
            pending,
            ..
        }) => {
            if failed == 0 && pending == 0 {
                remember_delivery(delivery_key, Instant::now());
                return Ok(plugin.respond(StatusCode::OK, 0, "ok"));
            }
            tracing::warn!(
                request_id = %request_id,
                delivered,
                failed,
                pending,
                "同步回退存在失败目标"
            );
            let message = if delivered == 0 {
                "推送失败，请稍后重试"
            } else {
                "部分目标推送失败"
            };
            Ok(plugin.respond(StatusCode::BAD_GATEWAY, 502, message))
        }
        Ok(SubmitOutcome::QueueUnavailable { delivery_id }) => {
            tracing::warn!(
                plugin_id,
                request_id = %request_id,
                delivery_id,
                "推送队列不可用且不允许同步回退"
            );
            Ok(plugin.respond(
                StatusCode::SERVICE_UNAVAILABLE,
                503,
                "推送队列繁忙，请稍后重试",
            ))
        }
        Err(SubmitError::Invalid(message)) => {
            Ok(plugin.respond(StatusCode::BAD_REQUEST, 400, &message))
        }
        Err(SubmitError::Unavailable(message)) => {
            Ok(plugin.respond(StatusCode::BAD_GATEWAY, 502, &message))
        }
        Err(SubmitError::Database) => Ok(plugin.respond(
            StatusCode::SERVICE_UNAVAILABLE,
            503,
            "数据库繁忙，请稍后重试",
        )),
    }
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
        .map(str::trim)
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
