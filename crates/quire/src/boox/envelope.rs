//! The BOOX JSON envelope: `code` and `result_code` are `0` on success and `-1` on failure.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

/// `200` with `{"code":0,"result_code":0,"data":…,"tokenExpiredAt":…}`.
pub fn ok(data: Value, token_expired_at: i64) -> Response {
    Json(json!({"code": 0, "result_code": 0, "data": data, "tokenExpiredAt": token_expired_at})).into_response()
}

/// `status` with `{"code":-1,"result_code":-1,"error":"<reason phrase>"}`.
pub fn fail(status: StatusCode) -> Response {
    let reason = status.canonical_reason().unwrap_or("Error");
    (status, Json(json!({"code": -1, "result_code": -1, "error": reason}))).into_response()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use axum::http::header;
    use http_body_util::BodyExt;
    use serde_json::json;

    use super::*;

    async fn body(res: Response) -> Value {
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap()
    }

    #[tokio::test]
    async fn ok_wraps_data() {
        let res = ok(json!({"a": 1}), 1_700_000_000);
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CONTENT_TYPE], "application/json");
        assert_eq!(
            body(res).await,
            json!({"code": 0, "result_code": 0, "data": {"a": 1}, "tokenExpiredAt": 1_700_000_000})
        );
    }

    #[tokio::test]
    async fn fail_uses_the_reason_phrase() {
        let res = fail(StatusCode::NOT_FOUND);
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(res.headers()[header::CONTENT_TYPE], "application/json");
        assert_eq!(body(res).await, json!({"code": -1, "result_code": -1, "error": "Not Found"}));
        let res = fail(StatusCode::NOT_IMPLEMENTED);
        assert_eq!(body(res).await, json!({"code": -1, "result_code": -1, "error": "Not Implemented"}));
    }
}
