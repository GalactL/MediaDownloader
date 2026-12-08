use std::fmt;

use axum::extract::{Request, State};
use axum::http::header::{
    self, ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HOST, ORIGIN, VARY,
};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::models::ErrorResponse;
use crate::token::constant_time_eq;

/// Maximum allowed HTTP request body size (`64 KiB`).
pub const MAX_BODY_BYTES: usize = 64 * 1024;

/// Security configuration enforced on every HTTP and WebSocket request.
#[derive(Clone)]
pub struct SecurityPolicy {
    /// Expected `Host` header value (`127.0.0.1:<actual_port>`).
    pub expected_host: String,
    /// Shared secret 256-bit hex token.
    pub token: String,
    /// Optional explicit allowlist of exact `Origin` values (e.g. pinned extension IDs).
    /// When empty, any valid `moz-extension://<uuid>` origin is accepted.
    pub allowed_origins: Vec<String>,
    /// Test-only escape hatch allowing requests without an `Origin` header.
    /// Always `false` in production `serve`.
    pub allow_missing_origin: bool,
}

impl fmt::Debug for SecurityPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecurityPolicy")
            .field("expected_host", &self.expected_host)
            .field("token", &"[REDACTED]")
            .field("allowed_origins", &self.allowed_origins)
            .field("allow_missing_origin", &self.allow_missing_origin)
            .finish()
    }
}

impl SecurityPolicy {
    /// Returns `true` if `host` matches `127.0.0.1:<actual_port>` exactly.
    #[must_use]
    pub fn is_valid_host(&self, host: &str) -> bool {
        host == self.expected_host
    }

    /// Returns `true` if `origin` is permitted by this policy.
    #[must_use]
    pub fn is_valid_origin(&self, origin: Option<&str>) -> bool {
        let Some(origin) = origin else {
            return self.allow_missing_origin;
        };

        if origin.is_empty() || origin.eq_ignore_ascii_case("null") {
            return false;
        }

        if !self.allowed_origins.is_empty() {
            return self.allowed_origins.iter().any(|allowed| allowed == origin);
        }

        is_valid_moz_extension_origin(origin)
    }

    /// Returns `true` if `candidate` matches the configured secret token in constant time.
    #[must_use]
    pub fn is_valid_token(&self, candidate: &str) -> bool {
        constant_time_eq(candidate.as_bytes(), self.token.as_bytes())
    }
}

/// Validates that `origin` has the exact form `moz-extension://<uuid>` with a canonical
/// 36-character UUID (`8-4-4-4-12` hex digits) and no path, query, fragment, or userinfo.
#[must_use]
pub fn is_valid_moz_extension_origin(origin: &str) -> bool {
    let Some(uuid) = origin.strip_prefix("moz-extension://") else {
        return false;
    };
    is_canonical_uuid(uuid)
}

fn is_canonical_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, &byte) in bytes.iter().enumerate() {
        match idx {
            8 | 13 | 18 | 23 => {
                if byte != b'-' {
                    return false;
                }
            }
            _ => {
                if !byte.is_ascii_hexdigit() {
                    return false;
                }
            }
        }
    }
    true
}

fn extract_bearer_token(request: &Request) -> Option<&str> {
    let raw = request.headers().get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("Bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

fn extract_ws_query_token(request: &Request) -> Option<String> {
    let path = request.uri().path();
    if path != "/ws" && !path.starts_with("/ws/") {
        return None;
    }
    let query = request.uri().query()?;
    for pair in query.split('&') {
        if let Some((key, value)) = pair.split_once('=') {
            if key == "token" && !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn is_json_content_type(request: &Request) -> bool {
    let Some(raw) = request
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let media_type = raw.split(';').next().unwrap_or("").trim();
    media_type.eq_ignore_ascii_case("application/json")
}

fn json_error(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(ErrorResponse::new(code, message))).into_response()
}

fn apply_cors_headers(response: &mut Response, origin: Option<&str>) {
    let headers = response.headers_mut();
    headers.insert(VARY, HeaderValue::from_static("Origin"));
    if let Some(origin_str) = origin {
        if let Ok(value) = HeaderValue::from_str(origin_str) {
            headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, value);
        }
    }
}

/// Axum middleware enforcing `Host`, `Origin`, `Content-Length`, `Content-Type`,
/// CORS preflight, and constant-time Bearer token authentication on every route.
pub async fn security_middleware(
    State(policy): State<SecurityPolicy>,
    request: Request,
    next: Next,
) -> Response {
    // 1. Validate Host header (DNS rebinding & header smuggling protection).
    let host_count = request.headers().get_all(HOST).iter().count();
    if host_count > 1 {
        return json_error(
            StatusCode::BAD_REQUEST,
            "duplicate_header",
            "En-tête Host dupliqué.",
        );
    }
    let host = request.headers().get(HOST).and_then(|v| v.to_str().ok());
    if !host.is_some_and(|h| policy.is_valid_host(h)) {
        return json_error(
            StatusCode::FORBIDDEN,
            "invalid_host",
            "En-tête Host refusé : seules les requêtes locales vers 127.0.0.1 sont autorisées.",
        );
    }

    // 2. Validate Origin header on both HTTP and WebSocket handshakes.
    let origin_count = request.headers().get_all(ORIGIN).iter().count();
    if origin_count > 1 {
        return json_error(
            StatusCode::BAD_REQUEST,
            "duplicate_header",
            "En-tête Origin dupliqué.",
        );
    }
    let origin = request
        .headers()
        .get(ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if !policy.is_valid_origin(origin.as_deref()) {
        return json_error(
            StatusCode::FORBIDDEN,
            "invalid_origin",
            "Origine refusée : seule l'extension Firefox autorisée peut accéder au démon local.",
        );
    }

    // Reject duplicate security-sensitive headers before further processing.
    if request.headers().get_all(AUTHORIZATION).iter().count() > 1 {
        let mut response = json_error(
            StatusCode::BAD_REQUEST,
            "duplicate_header",
            "En-tête Authorization dupliqué.",
        );
        apply_cors_headers(&mut response, origin.as_deref());
        return response;
    }
    if request.headers().get_all(CONTENT_LENGTH).iter().count() > 1 {
        let mut response = json_error(
            StatusCode::BAD_REQUEST,
            "duplicate_header",
            "En-tête Content-Length dupliqué.",
        );
        apply_cors_headers(&mut response, origin.as_deref());
        return response;
    }
    if request.headers().get_all(CONTENT_TYPE).iter().count() > 1 {
        let mut response = json_error(
            StatusCode::BAD_REQUEST,
            "duplicate_header",
            "En-tête Content-Type dupliqué.",
        );
        apply_cors_headers(&mut response, origin.as_deref());
        return response;
    }

    // 3. Handle CORS preflight OPTIONS after Host & Origin have been verified.
    if request.method() == Method::OPTIONS {
        let mut response = StatusCode::NO_CONTENT.into_response();
        apply_cors_headers(&mut response, origin.as_deref());
        let headers = response.headers_mut();
        headers.insert(
            ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, DELETE, OPTIONS"),
        );
        headers.insert(
            ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("Authorization, Content-Type"),
        );
        return response;
    }

    // 4. Enforce 256-bit Bearer token (Authorization header on all routes,
    //    or `?token=` query parameter exclusively on WebSocket upgrade routes).
    let token_valid = extract_bearer_token(&request).is_some_and(|tok| policy.is_valid_token(tok))
        || extract_ws_query_token(&request).is_some_and(|tok| policy.is_valid_token(&tok));

    if !token_valid {
        let mut response = json_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Jeton d'authentification manquant ou invalide.",
        );
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"mediadownloader\""),
        );
        apply_cors_headers(&mut response, origin.as_deref());
        return response;
    }

    // 5. Reject malformed, overflowing, or oversized Content-Length (> 64 KiB) early.
    if let Some(raw_cl) = request.headers().get(CONTENT_LENGTH) {
        let Some(cl_str) = raw_cl.to_str().ok() else {
            let mut response = json_error(
                StatusCode::BAD_REQUEST,
                "invalid_content_length",
                "En-tête Content-Length invalide.",
            );
            apply_cors_headers(&mut response, origin.as_deref());
            return response;
        };
        if cl_str.is_empty() || !cl_str.bytes().all(|b| b.is_ascii_digit()) {
            let mut response = json_error(
                StatusCode::BAD_REQUEST,
                "invalid_content_length",
                "En-tête Content-Length malformé.",
            );
            apply_cors_headers(&mut response, origin.as_deref());
            return response;
        }
        let Ok(content_length) = cl_str.parse::<u64>() else {
            let mut response = json_error(
                StatusCode::BAD_REQUEST,
                "invalid_content_length",
                "En-tête Content-Length hors limites.",
            );
            apply_cors_headers(&mut response, origin.as_deref());
            return response;
        };
        if content_length > MAX_BODY_BYTES as u64 {
            let mut response = json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "Le corps de la requête dépasse la limite autorisée de 64 Kio.",
            );
            apply_cors_headers(&mut response, origin.as_deref());
            return response;
        }
    }

    // 6. Enforce Content-Type: application/json on POST requests (CSRF hardening).
    if request.method() == Method::POST && !is_json_content_type(&request) {
        let mut response = json_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "Le type de contenu doit être application/json.",
        );
        apply_cors_headers(&mut response, origin.as_deref());
        return response;
    }

    let mut response = next.run(request).await;
    apply_cors_headers(&mut response, origin.as_deref());
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_moz_extension_origins() {
        assert!(is_valid_moz_extension_origin(
            "moz-extension://12345678-1234-4abc-8def-1234567890ab"
        ));
        assert!(!is_valid_moz_extension_origin("https://example.com"));
        assert!(!is_valid_moz_extension_origin("http://127.0.0.1:48791"));
        assert!(!is_valid_moz_extension_origin("null"));
        assert!(!is_valid_moz_extension_origin("moz-extension://not-a-uuid"));
        assert!(!is_valid_moz_extension_origin(
            "moz-extension://12345678-1234-4abc-8def-1234567890ab/path"
        ));
    }

    #[test]
    fn policy_enforces_host_and_origin() {
        let policy = SecurityPolicy {
            expected_host: "127.0.0.1:48791".to_string(),
            token: "a".repeat(64),
            allowed_origins: Vec::new(),
            allow_missing_origin: false,
        };

        assert!(policy.is_valid_host("127.0.0.1:48791"));
        assert!(!policy.is_valid_host("localhost:48791"));
        assert!(!policy.is_valid_host("evil.example:48791"));

        assert!(!policy.is_valid_origin(None));
        assert!(!policy.is_valid_origin(Some("https://example.com")));
        assert!(
            policy.is_valid_origin(Some("moz-extension://12345678-1234-4abc-8def-1234567890ab"))
        );

        let debug = format!("{policy:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains(&policy.token));
    }
}
