//! Higress external-auth and browser bootstrap endpoints for HTTP mappings.

use std::sync::Arc;

use axum::{
    extract::State,
    http::{
        HeaderMap, HeaderValue, StatusCode,
        header::{AUTHORIZATION, LOCATION, SET_COOKIE},
    },
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use uuid::Uuid;

use crate::storage::hash_secret;

use super::{ApiError, AppState};

const SESSION_TTL_SECONDS: i64 = 8 * 60 * 60;
const COOKIE: &str = "__Host-mwc-port-session";

impl AppState {
    pub fn set_port_login_origin(&mut self, origin: &str) -> Result<(), &'static str> {
        let url = url::Url::parse(origin).map_err(|_| "invalid port login origin")?;
        if url.scheme() != "https" || url.origin().ascii_serialization() != origin {
            return Err("port login origin must be a canonical HTTPS origin");
        }
        self.port_login_origin = Some(origin.to_owned());
        Ok(())
    }
}

/// Called only by Higress's fail-closed external-auth plugin. The plugin must
/// forward the original Host and URI but never client supplied identity headers.
pub(in crate::api) async fn authorize(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    verify_internal_caller(&state, &headers)?;
    let domain = state
        .config
        .port_mapping_public_domain
        .as_deref()
        .ok_or(ApiError::Unauthorized)?;
    let subdomain = subdomain_from_host(&headers, domain)?;
    let mapping = state
        .database
        .get_port_mapping_by_subdomain(&subdomain)
        .await
        .map_err(|_| ApiError::Unauthorized)?;
    let mapping_id = mapping.id;
    let workspace = state
        .database
        .get_workspace(mapping.workspace_id)
        .await
        .map_err(|_| ApiError::Unauthorized)?;
    if workspace.state != crate::workspaces::WorkspaceState::Ready
        || workspace.template.restricted_ssh
    {
        return Err(ApiError::Unauthorized);
    }
    let now = super::unix_timestamp()?;
    let uri = forwarded_uri(&headers).unwrap_or("/");
    // Consume bootstrap requests here even when another tab already signed in.
    // Passing the ticket through to the workspace would expose it in app logs.
    if let Some(query) = uri.strip_prefix("/_mwc/bootstrap?") {
        let ticket = ticket_from_uri(uri).ok_or(ApiError::Unauthorized)?;
        let next = url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == "next")
            .map(|(_, value)| value.into_owned());
        let response = redirect_response(local_path(next.as_deref().unwrap_or("/"))?)?;
        return exchange_ticket(&state, mapping_id, ticket, now, response).await;
    }
    if let Some(cookie) = cookie(&headers, COOKIE)
        && state
            .database
            .port_mapping_session_valid(mapping_id, &hash_secret(cookie), now)
            .await?
    {
        return Ok(StatusCode::OK.into_response());
    }
    if let Some(origin) = state.port_login_origin.as_deref()
        && browser_navigation(&headers)
    {
        let fragment = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("mwc-port", &mapping_id.to_string())
            .append_pair("workspace", &mapping.workspace_id.to_string())
            .append_pair("next", local_path(uri)?)
            .finish();
        return redirect_response(&format!("{origin}/#{fragment}"));
    }
    Err(ApiError::Unauthorized)
}

fn browser_navigation(headers: &HeaderMap) -> bool {
    let matches =
        |name: &str, expected: &str| headers.get(name).is_none_or(|value| value == expected);
    headers
        .get("x-forwarded-method")
        .is_some_and(|v| v == "GET")
        && matches("sec-fetch-mode", "navigate")
        && matches("sec-fetch-dest", "document")
        && headers
            .get("accept")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(',').any(|item| {
                    let mut parts = item.split(';').map(str::trim);
                    parts
                        .next()
                        .is_some_and(|mime| mime.eq_ignore_ascii_case("text/html"))
                        && !parts.any(|param| {
                            param.split_once('=').is_some_and(|(k, v)| {
                                k.trim().eq_ignore_ascii_case("q")
                                    && v.trim().parse::<f32>() == Ok(0.0)
                            })
                        })
                })
            })
}

fn local_path(path: &str) -> Result<&str, ApiError> {
    let pathname = path.split(['?', '#']).next().unwrap_or_default();
    if !pathname.starts_with('/')
        || pathname.starts_with("//")
        || pathname.contains('\\')
        || path.chars().any(char::is_control)
        || pathname == "/_mwc/bootstrap"
    {
        return Err(ApiError::Unauthorized);
    }
    Ok(path)
}

fn redirect_response(destination: &str) -> Result<Response, ApiError> {
    let mut response = StatusCode::SEE_OTHER.into_response();
    let headers = response.headers_mut();
    headers.insert(
        LOCATION,
        HeaderValue::from_str(destination).map_err(|_| ApiError::Unauthorized)?,
    );
    headers.insert("cache-control", HeaderValue::from_static("no-store"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    Ok(response)
}

/// The external-auth response itself performs the one-time browser bootstrap.
/// Returning the redirect here avoids a second Higress upstream hop while
/// ensuring the workspace process never receives or logs the ticket.
async fn exchange_ticket(
    state: &AppState,
    mapping_id: Uuid,
    ticket: &str,
    now: i64,
    mut response: Response,
) -> Result<Response, ApiError> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| ApiError::Unauthorized)?;
    let session = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let expires_at = now
        .checked_add(SESSION_TTL_SECONDS)
        .ok_or(ApiError::Unauthorized)?;
    if state
        .database
        .exchange_port_mapping_ticket(mapping_id, ticket, &hash_secret(&session), now, expires_at)
        .await?
        .is_none()
    {
        return Err(ApiError::Unauthorized);
    }
    let cookie = format!(
        "{COOKIE}={session}; Path=/; Max-Age={SESSION_TTL_SECONDS}; HttpOnly; Secure; SameSite=Lax"
    );
    response.headers_mut().insert(
        SET_COOKIE,
        HeaderValue::from_str(&cookie).map_err(|_| ApiError::Unauthorized)?,
    );
    Ok(response)
}

fn subdomain_from_host(headers: &HeaderMap, domain: &str) -> Result<String, ApiError> {
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get("host"))
        .and_then(|value| value.to_str().ok())
        .ok_or(ApiError::Unauthorized)?;
    let hostname = match host.split_once(':') {
        Some((hostname, port)) if port.parse::<u16>().is_ok() => hostname,
        Some(_) => return Err(ApiError::Unauthorized),
        None => host,
    };
    let hostname = hostname.trim_end_matches('.').to_ascii_lowercase();
    let suffix = format!(".{}", domain.to_ascii_lowercase());
    let label = hostname
        .strip_suffix(&suffix)
        .and_then(|label| label.strip_prefix("p-"))
        .ok_or(ApiError::Unauthorized)?;
    if label.is_empty()
        || label.len() > 61
        || !label
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !label
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !label
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return Err(ApiError::Unauthorized);
    }
    Ok(label.to_owned())
}

fn verify_internal_caller(state: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    let token = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    if !state.web_shell_internal_caller_allowed(token) {
        return Err(ApiError::Unauthorized);
    }
    Ok(())
}

fn forwarded_uri(headers: &HeaderMap) -> Option<&str> {
    headers.get("x-forwarded-uri").and_then(|v| v.to_str().ok())
}

fn ticket_from_uri(uri: &str) -> Option<&str> {
    uri.split_once('?')?.1.split('&').find_map(|v| {
        let (k, v) = v.split_once('=')?;
        (k == "ticket" && !v.is_empty()).then_some(v)
    })
}

fn cookie<'a>(headers: &'a HeaderMap, wanted: &str) -> Option<&'a str> {
    headers
        .get("cookie")?
        .to_str()
        .ok()?
        .split(';')
        .map(str::trim)
        .find_map(|part| part.strip_prefix(&format!("{wanted}=")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_hosts_require_the_exact_public_suffix_and_one_dns_label() {
        for host in [
            "p-preview.apps.example",
            "P-PREVIEW.apps.example:443",
            "p-preview.apps.example.",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("x-forwarded-host", host.parse().unwrap());
            assert_eq!(
                subdomain_from_host(&headers, "apps.example").unwrap(),
                "preview"
            );
        }
        for host in [
            "apps.example",
            "preview.apps.example",
            "wiki.apps.example",
            "harbor.apps.example",
            "p-preview.evil.example",
            "p-preview.apps.example.evil",
            "nested.p-preview.apps.example",
            "p--preview.apps.example",
            "p-preview-.apps.example",
            "p-preview_.apps.example",
            "p-preview.apps.example:garbage",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("x-forwarded-host", host.parse().unwrap());
            assert!(
                subdomain_from_host(&headers, "apps.example").is_err(),
                "{host}"
            );
        }
    }

    #[test]
    fn ticket_and_cookie_parsing_do_not_accept_near_matches() {
        assert_eq!(
            ticket_from_uri("/?other=one&ticket=valid_ticket&next=two"),
            Some("valid_ticket")
        );
        assert_eq!(ticket_from_uri("/?tickets=wrong"), None);
        let mut headers = HeaderMap::new();
        headers.insert(
            "cookie",
            HeaderValue::from_static("other=x; __Host-mwc-port-session=secret; x=y"),
        );
        assert_eq!(cookie(&headers, COOKIE), Some("secret"));
        assert_eq!(cookie(&headers, "session"), None);
    }
}
