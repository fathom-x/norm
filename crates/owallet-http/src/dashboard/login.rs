//! `GET|POST /wallet/login`, `POST /wallet/logout`.

use askama::Template;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::{attach_cookie, current_session, session_clear_cookie, session_set_cookie};
use crate::error::AppError;
use crate::session::SessionRole;
use crate::state::AppState;
use crate::templates::LoginTemplate;

#[derive(Debug, Default, Deserialize)]
pub struct LoginQuery {
    /// Set by logout, so signing out with `--loopback-login` on shows the
    /// form instead of signing straight back in.
    #[serde(default)]
    pub signed_out: Option<String>,
}

/// True when the request names this machine as its host: `localhost`, a
/// `127.x.x.x` address or `[::1]`, any port. Checked on top of the serve
/// being bound to a loopback address, because a page on another site can
/// reach a loopback port through DNS rebinding, and its requests then carry
/// that site's name as the host.
pub fn loopback_host(headers: &HeaderMap) -> bool {
    let Some(host) = headers
        .get(axum::http::header::HOST)
        .and_then(|h| h.to_str().ok())
    else {
        return false;
    };
    let host = host.trim();
    let name = if let Some(rest) = host.strip_prefix('[') {
        match rest.split_once(']') {
            Some((inner, port)) if port.is_empty() || port.starts_with(':') => inner,
            _ => return false,
        }
    } else {
        match host.rsplit_once(':') {
            Some((name, port))
                if !name.contains(':') && port.chars().all(|c| c.is_ascii_digit()) =>
            {
                name
            }
            Some(_) => return false,
            None => host,
        }
    };
    if name.eq_ignore_ascii_case("localhost") {
        return true;
    }
    name.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

pub async fn login_get(
    State(state): State<AppState>,
    Query(query): Query<LoginQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    if current_session(&state.sessions, &headers).is_some() {
        return Ok(Redirect::to("/wallet").into_response());
    }
    if state.loopback_login && query.signed_out.is_none() && loopback_host(&headers) {
        let token = state.sessions.insert(SessionRole::Admin);
        let mut headers = HeaderMap::new();
        attach_cookie(&mut headers, session_set_cookie(&token));
        return Ok((headers, Redirect::to("/wallet")).into_response());
    }
    let tpl = LoginTemplate {
        role: "wallet",
        identifier: String::new(),
        error: None,
    };
    Ok(Html(tpl.render()?).into_response())
}

#[derive(Debug, Deserialize)]
pub struct LoginForm {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub identifier: String,
    #[serde(default)]
    pub password: String,
}

pub async fn login_post(
    State(state): State<AppState>,
    Form(form): Form<LoginForm>,
) -> Result<Response, AppError> {
    let role_str = if form.role == "admin" {
        "admin"
    } else {
        "wallet"
    };

    let db = state
        .db
        .lock()
        .map_err(|e| AppError::Internal(format!("db mutex poisoned: {e}")))?;

    let resolved_role = if role_str == "admin" {
        if db.verify_password(&form.password)? {
            Some(SessionRole::Admin)
        } else {
            None
        }
    } else {
        match db.find_wallet_by_identifier(&form.identifier)? {
            Some(npub) => {
                if db.verify_wallet_password(&npub, &form.password)? {
                    Some(SessionRole::Wallet { npub })
                } else {
                    None
                }
            }
            None => None,
        }
    };

    let Some(role) = resolved_role else {
        let tpl = LoginTemplate {
            role: if role_str == "admin" {
                "admin"
            } else {
                "wallet"
            },
            identifier: form.identifier,
            error: Some("Invalid credentials.".into()),
        };
        return Ok((StatusCode::UNAUTHORIZED, Html(tpl.render()?)).into_response());
    };

    let token = state.sessions.insert(role);
    let mut headers = HeaderMap::new();
    attach_cookie(&mut headers, session_set_cookie(&token));
    Ok((headers, Redirect::to("/wallet")).into_response())
}

pub async fn logout_post(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    if let Some(raw) = headers.get(axum::http::header::COOKIE) {
        if let Ok(raw) = raw.to_str() {
            for c in cookie::Cookie::split_parse(raw).flatten() {
                if c.name() == crate::state::SESSION_COOKIE {
                    state.sessions.remove(c.value());
                }
            }
        }
    }
    let mut hmap = HeaderMap::new();
    attach_cookie(&mut hmap, session_clear_cookie());
    let to = if state.loopback_login {
        "/wallet/login?signed_out=1"
    } else {
        "/wallet/login"
    };
    Ok((hmap, Redirect::to(to)).into_response())
}
