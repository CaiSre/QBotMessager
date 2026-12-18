//! 统一错误类型：错误响应体为 `{"detail": "中文信息"}`，与前端提示约定一致。
//!
//! 错误响应约定：所有错误都返回 `{"detail": "<中文信息>"}`，
//! 前端 `web/lib/api.ts` 的 `detailOf()` 只取字符串分支。

use actix_web::http::StatusCode;
use actix_web::{HttpResponse, ResponseError};
use serde::Serialize;

/// 错误响应体。
#[derive(Debug, Serialize)]
pub struct ErrorBody {
    /// 中文错误信息。
    pub detail: String,
}

/// 应用级错误。
///
/// 变体与 HTTP 状态码一一对应，便于在处理器里直接 `?` 传播。
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    /// 400：请求本身不合法。
    #[error("{0}")]
    BadRequest(String),
    /// 401：未登录或凭据无效。
    #[error("{0}")]
    Unauthorized(String),
    /// 403：已登录但权限不足。
    #[error("{0}")]
    Forbidden(String),
    /// 404：目标不存在。
    #[error("{0}")]
    NotFound(String),
    /// 409：与现有资源冲突（重复用户名、Passkey 已绑定等）。
    #[error("{0}")]
    Conflict(String),
    /// 422：字段校验失败。
    #[error("{0}")]
    Validation(String),
    /// 429：触发限速；`retry_after` 为建议的 Retry-After 秒数。
    #[error("{message}")]
    RateLimited {
        /// 中文错误信息。
        message: String,
        /// 建议客户端等待的秒数。
        retry_after: u64,
    },
    /// 503：数据库繁忙（连接池等待超时等）。
    #[error("{0}")]
    DatabaseBusy(String),
    /// 503：服务配置缺失或非法，需运维修正配置。
    #[error("{0}")]
    Configuration(String),
    /// 502：外部服务（QQ、OAuth、SMTP、GitHub）调用失败。
    #[error("{0}")]
    ExternalService(String),
    /// 500：内部错误。
    #[error("{0}")]
    Internal(String),
}

impl AppError {
    /// 400 请求不合法。
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::BadRequest(message.into())
    }

    /// 401 未登录。
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::Unauthorized(message.into())
    }

    /// 403 无权限。
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::Forbidden(message.into())
    }

    /// 404 未找到。
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::NotFound(message.into())
    }

    /// 409 冲突。
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict(message.into())
    }

    /// 422 校验失败。
    pub fn validation(message: impl Into<String>) -> Self {
        Self::Validation(message.into())
    }

    /// 429 限速，带 Retry-After 秒数。
    pub fn rate_limited(message: impl Into<String>, retry_after: u64) -> Self {
        Self::RateLimited {
            message: message.into(),
            retry_after,
        }
    }

    /// 503 数据库繁忙。
    pub fn database_busy(message: impl Into<String>) -> Self {
        Self::DatabaseBusy(message.into())
    }

    /// 503 配置缺失或非法。
    pub fn configuration(message: impl Into<String>) -> Self {
        Self::Configuration(message.into())
    }

    /// 502 外部服务失败。
    pub fn external_service(message: impl Into<String>) -> Self {
        Self::ExternalService(message.into())
    }

    /// 500 内部错误。
    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }

    /// 响应体中的中文信息。
    pub fn detail(&self) -> &str {
        match self {
            Self::BadRequest(m)
            | Self::Unauthorized(m)
            | Self::Forbidden(m)
            | Self::NotFound(m)
            | Self::Conflict(m)
            | Self::Validation(m)
            | Self::DatabaseBusy(m)
            | Self::Configuration(m)
            | Self::ExternalService(m)
            | Self::Internal(m) => m,
            Self::RateLimited { message, .. } => message,
        }
    }

    /// 429 时携带的 Retry-After 秒数。
    pub fn retry_after(&self) -> Option<u64> {
        match self {
            Self::RateLimited { retry_after, .. } => Some(*retry_after),
            _ => None,
        }
    }
}

/// 请求体 JSON 解析错误的统一映射。
///
/// 校验失败返回 422；请求体过大映射为 400；`detail` 一律使用中文，
/// 前端 `detailOf()` 只取字符串分支。各端点只需各自设定 body 上限。
pub fn json_payload_error(err: actix_web::error::JsonPayloadError) -> AppError {
    use actix_web::error::JsonPayloadError;

    match err {
        JsonPayloadError::ContentType => AppError::validation("请求体必须是 application/json"),
        JsonPayloadError::Deserialize(_) => AppError::validation("请求体字段缺失或格式非法"),
        JsonPayloadError::Overflow { .. } | JsonPayloadError::OverflowKnownLength { .. } => {
            AppError::bad_request("请求体过大")
        }
        _ => AppError::validation("请求体格式非法"),
    }
}

impl ResponseError for AppError {
    fn status_code(&self) -> StatusCode {
        match self {
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::Validation(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::DatabaseBusy(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Configuration(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::ExternalService(_) => StatusCode::BAD_GATEWAY,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn error_response(&self) -> HttpResponse {
        let mut builder = HttpResponse::build(self.status_code());
        if let Some(retry_after) = self.retry_after() {
            builder.insert_header(("Retry-After", retry_after.to_string()));
        }
        builder.json(ErrorBody {
            detail: self.detail().to_string(),
        })
    }
}

/// 数据库错误是否属于可重试的繁忙类别。
///
/// 死锁由 SQLSTATE `40001` 标识；MySQL `1205`（锁等待超时）/ `1213`（死锁）
/// 是错误号，需从驱动错误下转型后读取 `number()`。
fn is_busy_database_error(sqlstate: &str, mysql_number: Option<u16>) -> bool {
    sqlstate == "40001" || matches!(mysql_number, Some(1205 | 1213))
}

impl From<sqlx::Error> for AppError {
    fn from(err: sqlx::Error) -> Self {
        match &err {
            // 连接池等待超时：交给调用方重试，而不是暴露成 500。
            sqlx::Error::PoolTimedOut => Self::database_busy("数据库繁忙，请稍后重试"),
            sqlx::Error::Database(db_err) => {
                let sqlstate = db_err.code().unwrap_or_default();
                let mysql_number = db_err
                    .try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
                    .map(sqlx::mysql::MySqlDatabaseError::number);
                if is_busy_database_error(&sqlstate, mysql_number) {
                    Self::database_busy("数据库繁忙，请稍后重试")
                } else {
                    tracing::error!(error = %db_err, "数据库操作失败");
                    Self::internal("数据库操作失败")
                }
            }
            other => {
                tracing::error!(error = %other, "数据库操作失败");
                Self::internal("数据库操作失败")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_codes_match_contract() {
        assert_eq!(
            AppError::unauthorized("未登录").status_code(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            AppError::forbidden("无权限").status_code(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            AppError::not_found("不存在").status_code(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            AppError::conflict("已存在").status_code(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            AppError::validation("字段非法").status_code(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            AppError::rate_limited("太频繁", 30).status_code(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            AppError::database_busy("忙").status_code(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            AppError::configuration("未配置").status_code(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            AppError::external_service("失败").status_code(),
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(
            AppError::internal("炸了").status_code(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn detail_is_chinese_message() {
        assert_eq!(AppError::not_found("通道不存在").detail(), "通道不存在");
        assert_eq!(AppError::rate_limited("慢一点", 5).retry_after(), Some(5));
        assert_eq!(AppError::not_found("x").retry_after(), None);
    }

    struct TestDatabaseError {
        message: &'static str,
        code: Option<&'static str>,
    }

    impl std::fmt::Display for TestDatabaseError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.message)
        }
    }

    impl std::fmt::Debug for TestDatabaseError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("TestDatabaseError")
                .field("message", &self.message)
                .field("code", &self.code)
                .finish()
        }
    }

    impl std::error::Error for TestDatabaseError {}

    impl sqlx::error::DatabaseError for TestDatabaseError {
        fn message(&self) -> &str {
            self.message
        }

        fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
            self.code.map(std::borrow::Cow::Borrowed)
        }

        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }

        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }
    }

    fn test_db_error(code: Option<&'static str>) -> sqlx::Error {
        sqlx::Error::Database(Box::new(TestDatabaseError {
            message: "database failure",
            code,
        }))
    }

    #[test]
    fn sqlx_errors_map_to_retryable_busy_or_internal() {
        assert!(is_busy_database_error("40001", None));
        assert!(is_busy_database_error("HY000", Some(1205)));
        assert!(is_busy_database_error("HY000", Some(1213)));
        assert!(!is_busy_database_error("HY000", Some(1062)));
        assert!(!is_busy_database_error("42S02", None));

        let timeout = AppError::from(sqlx::Error::PoolTimedOut);
        assert_eq!(timeout.status_code(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(timeout.detail(), "数据库繁忙，请稍后重试");

        let internal = AppError::from(sqlx::Error::RowNotFound);
        assert_eq!(internal.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(internal.detail(), "数据库操作失败");
    }

    #[test]
    fn sqlx_database_error_distinguishes_sqlstate_busy_from_ordinary_errors() {
        let busy = AppError::from(test_db_error(Some("40001")));
        assert_eq!(busy.status_code(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(busy.detail(), "数据库繁忙，请稍后重试");
        assert_eq!(busy.retry_after(), None);

        let ordinary = AppError::from(test_db_error(Some("42S02")));
        assert_eq!(ordinary.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(ordinary.detail(), "数据库操作失败");

        let without_code = AppError::from(test_db_error(None));
        assert_eq!(
            without_code.status_code(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(without_code.detail(), "数据库操作失败");
    }

    #[actix_web::test]
    async fn error_responses_share_json_shape_and_retry_after_is_429_only() {
        use actix_web::body::to_bytes;
        use actix_web::http::header::{CONTENT_TYPE, RETRY_AFTER};

        let cases = [
            (AppError::bad_request("请求非法"), StatusCode::BAD_REQUEST),
            (AppError::unauthorized("未登录"), StatusCode::UNAUTHORIZED),
            (AppError::forbidden("无权限"), StatusCode::FORBIDDEN),
            (AppError::not_found("不存在"), StatusCode::NOT_FOUND),
            (AppError::conflict("已存在"), StatusCode::CONFLICT),
            (
                AppError::validation("字段非法"),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                AppError::database_busy("数据库繁忙"),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                AppError::configuration("配置缺失"),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                AppError::external_service("外部失败"),
                StatusCode::BAD_GATEWAY,
            ),
            (
                AppError::internal("内部错误"),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ];
        for (err, expected_status) in cases {
            let expected_detail = err.detail().to_string();
            let response = err.error_response();
            assert_eq!(response.status(), expected_status);
            assert!(response.headers().get(RETRY_AFTER).is_none());
            assert_eq!(
                response.headers().get(CONTENT_TYPE).unwrap(),
                "application/json"
            );
            let body = to_bytes(response.into_body()).await.unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json, serde_json::json!({"detail": expected_detail}));
        }

        let limited = AppError::rate_limited("操作过于频繁", 30);
        let response = limited.error_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers().get(RETRY_AFTER).unwrap(), "30");
        assert_eq!(
            response.headers().get(CONTENT_TYPE).unwrap(),
            "application/json"
        );
        let body = to_bytes(response.into_body()).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json, serde_json::json!({"detail": "操作过于频繁"}));
    }

    #[test]
    fn rate_limited_response_carries_retry_after_header() {
        use actix_web::ResponseError;

        let response = AppError::rate_limited("操作过于频繁", 30).error_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers().get("retry-after").unwrap(), "30");
    }

    #[test]
    fn configuration_is_service_unavailable_without_retry_after() {
        let err = AppError::configuration("未配置对外访问地址");
        assert_eq!(err.status_code(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(err.detail(), "未配置对外访问地址");
        assert_eq!(err.retry_after(), None);
    }
}
