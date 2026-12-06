use crate::fs_util;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tauri::webview::cookie::{time::OffsetDateTime, SameSite};
use tauri::webview::Cookie;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};
use tokio::sync::Mutex;

pub const UFORA_HOME_URL: &str = "https://ufora.ugent.be/d2l/home";
pub const UFORA_SSO_LOGIN_URL: &str =
    "https://elosp.ugent.be/welcome/uforalogin?target=%2fd2l%2fhome";
pub const LOGIN_WINDOW_LABEL: &str = "ufora-login";
pub const SILENT_REFRESH_LABEL: &str = "ufora-silent-refresh";

const ABOUT_BLANK_URL: &str = "about:blank";
const UFORA_HOST: &str = "ufora.ugent.be";
const UFORA_XSRF_URL: &str = "https://ufora.ugent.be/d2l/lp/auth/xsrf-tokens";
const UFORA_TOKEN_URL: &str = "https://ufora.ugent.be/d2l/lp/auth/oauth2/token";
const HTTP_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36";
const SESSION_FILENAME: &str = "session.json";
const MIN_CAPTURE_LIFETIME_SECONDS: f64 = 10.0 * 60.0;
const SILENT_REFRESH_TIMEOUT_SECONDS: u64 = 25;
const AUTH_COOKIE_DOMAINS: [&str; 2] = ["ugent.be", "microsoftonline.com"];
const FORCE_TOKEN_REFRESH_SCRIPT: &str = "window.__ufora_force_token_refresh = true;";

const AUTO_AUTH_AND_TOKEN_SCRIPT: &str = r##"
(function() {
    if (window.__ufora_auth_installed) return;
    window.__ufora_auth_installed = true;

    function parseJwtExp(jwt) {
        try {
            const parts = jwt.split('.');
            if (parts.length < 2) return 0;
            const b64 = parts[1].replace(/-/g, '+').replace(/_/g, '/');
            const json = atob(b64);
            const payload = JSON.parse(json);
            return Number(payload.exp || 0);
        } catch (_) {
            return 0;
        }
    }

    function submitToken(token) {
        if (window.__ufora_auth_completed) return;
        window.__ufora_auth_completed = true;
        window.location.href = 'https://ufora.ugent.be/__auth_done?token=' + encodeURIComponent(token);
    }

    function checkAuth() {
        const host = window.location.hostname || "";
        const href = window.location.href || "";
        const nowSec = Date.now() / 1000;

        // 1. Microsoft Entra SSO (login.microsoftonline.com / login.microsoft.com)
        if (host.includes("microsoftonline.com") || host.includes("microsoft.com")) {
            // Auto-click account tile once if presented with account picker
            try {
                if (!sessionStorage.getItem('__ufora_tile_clicked')) {
                    const tile = document.querySelector(
                        "[data-test-id$='@ugent.be'], [data-test-id$='@UGent.be'], [data-test-id*='ugent'], .tile [role='button']:not(#otherTile), div[data-report-value='Email_Picker_Tile']"
                    );
                    if (tile) {
                        sessionStorage.setItem('__ufora_tile_clicked', '1');
                        setTimeout(function() {
                            try { tile.click(); } catch (_) {}
                        }, 400);
                    }
                }
            } catch (_) {}

            // Auto-click "Yes" on "Stay signed in?" (KMSI)
            try {
                if (!sessionStorage.getItem('__ufora_kmsi_clicked')) {
                    const dontShowCheckbox = document.querySelector("input[name='DontShowAgain'], #KmsiCheckboxField");
                    if (dontShowCheckbox && !dontShowCheckbox.checked) {
                        try { dontShowCheckbox.click(); } catch (_) {}
                    }
                    const yesBtn = document.querySelector("#idSIButton9, input[id='idSIButton9'], button[id='idSIButton9']");
                    if (yesBtn) {
                        sessionStorage.setItem('__ufora_kmsi_clicked', '1');
                        setTimeout(function() {
                            try { yesBtn.click(); } catch (_) {}
                        }, 400);
                    }
                }
            } catch (_) {}
        }

        // 2. UGent Elosp portal
        if (host.includes("elosp.ugent.be")) {
            try {
                if (!sessionStorage.getItem('__ufora_elosp_clicked')) {
                    const uforaLink = document.querySelector("a[href*='uforalogin'], a[href*='d2l']");
                    if (uforaLink) {
                        sessionStorage.setItem('__ufora_elosp_clicked', '1');
                        setTimeout(function() {
                            try { uforaLink.click(); } catch (_) {}
                        }, 300);
                    }
                }
            } catch (_) {}
        }

        // 3. Ufora Login Landing page (if redirected to /d2l/login or /d2l/lp/auth/login)
        if (host.includes("ufora.ugent.be") && (href.includes("/d2l/login") || href.includes("/d2l/lp/auth/login"))) {
            try {
                if (!sessionStorage.getItem('__ufora_saml_clicked')) {
                    const loginBtn = document.querySelector("a[href*='uforalogin'], a[href*='saml']");
                    if (loginBtn) {
                        sessionStorage.setItem('__ufora_saml_clicked', '1');
                        setTimeout(function() {
                            try { loginBtn.click(); } catch (_) {}
                        }, 300);
                    }
                }
            } catch (_) {}
        }

        // 4. Ufora Authenticated page -> extract token
        if (host.includes("ufora.ugent.be") && (href.includes("/d2l/home") || href.includes("/d2l/"))) {
            // Interactive sign-in may reuse a valid token already held by Brightspace. A forced
            // refresh deliberately skips this cache and requests a new token below.
            if (!window.__ufora_force_token_refresh) {
                try {
                    const raw = window.localStorage.getItem('D2L.Fetch.Tokens');
                    if (raw) {
                        const data = JSON.parse(raw);
                        let bestToken = null;
                        let bestExp = 0;
                        for (const item of Object.values(data)) {
                            if (item && item.access_token && item.access_token.startsWith('eyJ')) {
                                const exp = parseJwtExp(item.access_token);
                                if (exp > (nowSec + 600) && exp > bestExp) {
                                    bestToken = item.access_token;
                                    bestExp = exp;
                                }
                            }
                        }
                        if (bestToken) {
                            submitToken(bestToken);
                            return;
                        }
                    }
                } catch (_) {}
            }

            // Request fresh token from D2L oauth endpoint
            if (window.__ufora_token_requesting) return;
            window.__ufora_token_requesting = true;
            (async function() {
                try {
                    let xsrf = null;
                    try {
                        xsrf = window.localStorage.getItem('XSRF.Token');
                    } catch (_) {}

                    if (!xsrf) {
                        const xsrfResp = await window.fetch('/d2l/lp/auth/xsrf-tokens', { credentials: 'include' });
                        if (xsrfResp.ok) {
                            const xsrfData = await xsrfResp.json();
                            xsrf = xsrfData.referrerToken;
                            try {
                                window.localStorage.setItem('XSRF.Token', xsrf);
                            } catch (_) {}
                        }
                    }
                    if (xsrf) {
                        const tokenResp = await window.fetch('/d2l/lp/auth/oauth2/token', {
                            method: 'POST',
                            credentials: 'include',
                            headers: {
                                'Content-Type': 'application/x-www-form-urlencoded',
                                'X-Csrf-Token': xsrf,
                            },
                            body: 'scope=*:*:*',
                        });
                        if (tokenResp.ok) {
                            const tokenData = await tokenResp.json();
                            if (tokenData && tokenData.access_token) {
                                const exp = parseJwtExp(tokenData.access_token);
                                if (exp > (nowSec + 600)) {
                                    submitToken(tokenData.access_token);
                                }
                            }
                        }
                    }
                } catch (_) {
                    // A later interval retries while the saved browser session remains valid.
                } finally {
                    window.__ufora_token_requesting = false;
                }
            })();
        }
    }

    // Intercept fetch ONLY on ufora.ugent.be to capture Bearer tokens from live requests
    try {
        if (window.location.hostname.includes("ufora.ugent.be") && !window.__ufora_force_token_refresh) {
            const origFetch = window.fetch;
            window.fetch = function(...args) {
                try {
                    const req = args[0];
                    const opts = args[1] || {};
                    let auth = null;
                    if (opts.headers) {
                        if (typeof opts.headers.get === 'function') {
                            auth = opts.headers.get('authorization') || opts.headers.get('Authorization');
                        } else {
                            auth = opts.headers['authorization'] || opts.headers['Authorization'];
                        }
                    } else if (req && req.headers && typeof req.headers.get === 'function') {
                        auth = req.headers.get('authorization') || req.headers.get('Authorization');
                    }
                    if (auth && typeof auth === 'string' && auth.startsWith('Bearer eyJ')) {
                        const tok = auth.substring(7);
                        const exp = parseJwtExp(tok);
                        if (exp > ((Date.now() / 1000) + 600)) {
                            submitToken(tok);
                        }
                    }
                } catch (_) {}
                return origFetch.apply(this, args);
            };
        }
    } catch (_) {}

    checkAuth();
    setInterval(checkAuth, 1000);
})();
"##;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct D2lToken {
    pub token: String,
    pub exp: Option<f64>,
    pub sub: Option<String>,
    pub tenant: Option<String>,
    #[serde(default)]
    pub captured_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedSession {
    #[serde(default)]
    saved_at: i64,
    #[serde(default)]
    cookies: Vec<SavedCookie>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedCookie {
    name: String,
    value: String,
    domain: String,
    #[serde(default = "default_cookie_path")]
    path: String,
    #[serde(default = "session_cookie_expiry")]
    expires: f64,
    #[serde(default, rename = "httpOnly", alias = "http_only")]
    http_only: bool,
    #[serde(default)]
    secure: bool,
    #[serde(default, rename = "sameSite", alias = "same_site")]
    same_site: Option<String>,
}

fn default_cookie_path() -> String {
    "/".to_string()
}

fn session_cookie_expiry() -> f64 {
    -1.0
}

pub fn get_token_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".d2l")
        .join("token.json")
}

pub fn get_session_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".d2l")
        .join(SESSION_FILENAME)
}

pub fn parse_jwt_claims(token: &str) -> Option<(Option<f64>, Option<String>, Option<String>)> {
    let payload_part = token.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD
        .decode(payload_part)
        .or_else(|_| URL_SAFE.decode(payload_part))
        .ok()?;

    let val: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    let exp = val.get("exp").and_then(|v| v.as_f64());
    let sub = val.get("sub").and_then(|v| match v {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    });
    let tenant = val
        .get("tenantid")
        .and_then(|v| v.as_str().map(|s| s.to_string()));

    Some((exp, sub, tenant))
}

fn token_has_minimum_lifetime(token: &str, min_remaining_seconds: f64) -> bool {
    let Some((Some(exp), _, _)) = parse_jwt_claims(token) else {
        return false;
    };
    chrono::Utc::now().timestamp() as f64 + min_remaining_seconds < exp
}

fn is_auth_cookie_domain(domain: &str) -> bool {
    let host = domain.trim_start_matches('.').to_ascii_lowercase();
    AUTH_COOKIE_DOMAINS
        .iter()
        .any(|allowed| host == *allowed || host.ends_with(&format!(".{allowed}")))
}

fn same_site_name(same_site: Option<SameSite>) -> Option<String> {
    same_site.map(|value| match value {
        SameSite::Strict => "Strict".to_string(),
        SameSite::Lax => "Lax".to_string(),
        SameSite::None => "None".to_string(),
    })
}

fn saved_cookie_from_webview(cookie: &Cookie<'_>) -> Option<SavedCookie> {
    let domain = cookie.domain()?.to_string();
    if !is_auth_cookie_domain(&domain) {
        return None;
    }

    Some(SavedCookie {
        name: cookie.name().to_string(),
        value: cookie.value().to_string(),
        domain,
        path: cookie.path().unwrap_or("/").to_string(),
        expires: cookie
            .expires_datetime()
            .map(|expiry| expiry.unix_timestamp() as f64)
            .unwrap_or_else(session_cookie_expiry),
        http_only: cookie.http_only().unwrap_or(false),
        secure: cookie.secure().unwrap_or(false),
        same_site: same_site_name(cookie.same_site()),
    })
}

fn webview_cookie_from_saved(saved: &SavedCookie, now: f64) -> Option<Cookie<'static>> {
    if !is_auth_cookie_domain(&saved.domain) || (saved.expires > 0.0 && saved.expires <= now) {
        return None;
    }

    let mut builder = Cookie::build((saved.name.clone(), saved.value.clone()))
        .domain(saved.domain.clone())
        .path(if saved.path.is_empty() {
            default_cookie_path()
        } else {
            saved.path.clone()
        })
        .http_only(saved.http_only)
        .secure(saved.secure);

    if saved.expires > 0.0 {
        if let Ok(expiry) = OffsetDateTime::from_unix_timestamp(saved.expires as i64) {
            builder = builder.expires(expiry);
        }
    }

    builder = match saved.same_site.as_deref() {
        Some(value) if value.eq_ignore_ascii_case("strict") => builder.same_site(SameSite::Strict),
        Some(value) if value.eq_ignore_ascii_case("lax") => builder.same_site(SameSite::Lax),
        Some(value) if value.eq_ignore_ascii_case("none") => builder.same_site(SameSite::None),
        _ => builder,
    };

    Some(builder.build())
}

fn write_private_file(path: &std::path::Path, contents: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed to create auth directory: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("Failed to secure auth directory: {e}"))?;
        }
    }

    let temporary = path.with_extension("tmp");
    fs::write(&temporary, contents).map_err(|e| format!("Failed to write auth state: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("Failed to secure auth state: {e}"))?;
    }
    fs_util::atomic_replace(&temporary, path).map_err(|e| format!("Failed to save auth state: {e}"))
}

fn save_session_cookies(window: &tauri::WebviewWindow) -> Result<usize, String> {
    let cookies = window
        .cookies()
        .map_err(|e| format!("Failed to read browser session cookies: {e}"))?;
    if !ACCEPT_AUTH_RESULTS.load(Ordering::SeqCst) {
        return Ok(0);
    }
    let cookies: Vec<SavedCookie> = cookies
        .iter()
        .filter_map(saved_cookie_from_webview)
        .collect();
    let count = cookies.len();
    let session = SavedSession {
        saved_at: chrono::Utc::now().timestamp(),
        cookies,
    };
    let contents = serde_json::to_vec_pretty(&session)
        .map_err(|e| format!("Failed to serialize browser session: {e}"))?;
    write_private_file(&get_session_path(), &contents)?;
    Ok(count)
}

fn cookie_applies_to_host(cookie_domain: &str, host: &str) -> bool {
    let normalized_host = host.to_ascii_lowercase();
    let trimmed = cookie_domain.trim().to_ascii_lowercase();
    let dom = trimmed.trim_start_matches('.');
    if dom.is_empty() {
        return false;
    }
    dom == normalized_host
        || (trimmed.starts_with('.') && normalized_host.ends_with(&format!(".{dom}")))
}

fn load_saved_session() -> SavedSession {
    let Ok(contents) = fs::read_to_string(get_session_path()) else {
        return SavedSession {
            saved_at: 0,
            cookies: Vec::new(),
        };
    };
    serde_json::from_str::<SavedSession>(&contents).unwrap_or(SavedSession {
        saved_at: 0,
        cookies: Vec::new(),
    })
}

fn write_saved_session(session: &SavedSession) -> Result<(), String> {
    let contents = serde_json::to_vec_pretty(session)
        .map_err(|e| format!("Failed to serialize browser session: {e}"))?;
    write_private_file(&get_session_path(), &contents)
}

fn build_cookie_header_for_host(cookies: &[SavedCookie], host: &str, now: f64) -> Option<String> {
    let pairs: Vec<String> = cookies
        .iter()
        .filter(|cookie| {
            cookie_applies_to_host(&cookie.domain, host)
                && !(cookie.expires > 0.0 && cookie.expires <= now)
        })
        .map(|cookie| format!("{}={}", cookie.name, cookie.value))
        .collect();
    if pairs.is_empty() {
        None
    } else {
        Some(pairs.join("; "))
    }
}

fn parse_set_cookie_header(raw: &str, default_domain: &str, now: f64) -> Option<SavedCookie> {
    let mut parts = raw.split(';');
    let name_value = parts.next()?.trim();
    let (name, value) = name_value.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }

    let mut domain = default_domain.to_ascii_lowercase();
    let mut path = default_cookie_path();
    let mut expires = session_cookie_expiry();
    let mut has_max_age = false;
    let mut http_only = false;
    let mut secure = false;
    let mut same_site = None;

    for attr in parts {
        let attr = attr.trim();
        if attr.is_empty() {
            continue;
        }
        if let Some((key, val)) = attr.split_once('=') {
            let key = key.trim().to_ascii_lowercase();
            let val = val.trim();
            match key.as_str() {
                "domain" if !val.is_empty() => domain = val.to_ascii_lowercase(),
                "path" if !val.is_empty() => path = val.to_string(),
                "max-age" => {
                    if let Ok(seconds) = val.parse::<i64>() {
                        has_max_age = true;
                        expires = if seconds <= 0 {
                            1.0
                        } else {
                            now + seconds as f64
                        };
                    }
                }
                "expires" if !has_max_age => {
                    let normalized = val.replace("GMT", "+0000").replace("UTC", "+0000");
                    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(&normalized) {
                        let ts = dt.timestamp() as f64;
                        expires = if ts <= 0.0 { 1.0 } else { ts };
                    }
                }
                "samesite" => {
                    same_site = if val.eq_ignore_ascii_case("strict") {
                        Some("Strict".to_string())
                    } else if val.eq_ignore_ascii_case("lax") {
                        Some("Lax".to_string())
                    } else if val.eq_ignore_ascii_case("none") {
                        Some("None".to_string())
                    } else {
                        None
                    };
                }
                _ => {}
            }
        } else if attr.eq_ignore_ascii_case("httponly") {
            http_only = true;
        } else if attr.eq_ignore_ascii_case("secure") {
            secure = true;
        }
    }

    if !is_auth_cookie_domain(&domain) {
        return None;
    }

    Some(SavedCookie {
        name: name.to_string(),
        value: value.trim().to_string(),
        domain,
        path,
        expires,
        http_only,
        secure,
        same_site,
    })
}

fn merge_cookies_into_session(
    cookies: &mut Vec<SavedCookie>,
    updates: &[SavedCookie],
    now: f64,
) -> bool {
    let mut changed = false;
    for update in updates {
        let update_domain = update.domain.trim_start_matches('.').to_ascii_lowercase();
        let expired = update.expires > 0.0 && update.expires <= now;
        let existing_idx = cookies.iter().position(|c| {
            c.name == update.name
                && c.path == update.path
                && c.domain
                    .trim_start_matches('.')
                    .eq_ignore_ascii_case(&update_domain)
        });

        match (existing_idx, expired) {
            (Some(idx), true) => {
                cookies.remove(idx);
                changed = true;
            }
            (None, true) => {}
            (Some(idx), false) => {
                cookies[idx] = update.clone();
                changed = true;
            }
            (None, false) => {
                cookies.push(update.clone());
                changed = true;
            }
        }
    }
    changed
}

fn collect_set_cookies(headers: &reqwest::header::HeaderMap, now: f64) -> Vec<SavedCookie> {
    headers
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|val| val.to_str().ok())
        .filter_map(|raw| parse_set_cookie_header(raw, UFORA_HOST, now))
        .collect()
}

/// Attempt a direct HTTP token renewal using persisted Brightspace session cookies.
///
/// Routine hourly token refreshes only need Brightspace's `d2lSessionVal` / `d2lSecureSessionVal`
/// cookies to call `/d2l/lp/auth/xsrf-tokens` and `/d2l/lp/auth/oauth2/token`, avoiding any
/// WebView or native `NSWindow` allocation unless the Brightspace session itself has expired.
async fn try_http_token_refresh(min_remaining_seconds: f64) -> bool {
    let now = chrono::Utc::now().timestamp() as f64;
    let mut session = load_saved_session();
    let Some(initial_cookie_header) =
        build_cookie_header_for_host(&session.cookies, UFORA_HOST, now)
    else {
        return false;
    };

    let Ok(client) = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(15))
        .user_agent(HTTP_USER_AGENT)
        .build()
    else {
        return false;
    };

    let Ok(xsrf_resp) = client
        .get(UFORA_XSRF_URL)
        .header(reqwest::header::COOKIE, &initial_cookie_header)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
    else {
        return false;
    };

    if !xsrf_resp.status().is_success() {
        return false;
    }

    let mut cookie_updates = collect_set_cookies(xsrf_resp.headers(), now);
    let Ok(xsrf_json) = xsrf_resp.json::<serde_json::Value>().await else {
        return false;
    };
    let Some(xsrf_token) = xsrf_json
        .get("referrerToken")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    else {
        return false;
    };

    let mut working_cookies = session.cookies.clone();
    merge_cookies_into_session(&mut working_cookies, &cookie_updates, now);
    let Some(token_cookie_header) = build_cookie_header_for_host(&working_cookies, UFORA_HOST, now)
    else {
        return false;
    };

    let Ok(token_resp) = client
        .post(UFORA_TOKEN_URL)
        .header(reqwest::header::COOKIE, token_cookie_header)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .header("X-Csrf-Token", xsrf_token)
        .body("scope=*:*:*")
        .send()
        .await
    else {
        return false;
    };

    if !token_resp.status().is_success() {
        return false;
    }

    cookie_updates.extend(collect_set_cookies(token_resp.headers(), now));
    let Ok(token_json) = token_resp.json::<serde_json::Value>().await else {
        return false;
    };
    let Some(access_token) = token_json.get("access_token").and_then(|v| v.as_str()) else {
        return false;
    };

    let required_lifetime = min_remaining_seconds.max(MIN_CAPTURE_LIFETIME_SECONDS);
    if !token_has_minimum_lifetime(access_token, required_lifetime) {
        return false;
    }

    if !ACCEPT_AUTH_RESULTS.load(Ordering::SeqCst) || save_token_str(access_token).is_err() {
        return false;
    }

    if !cookie_updates.is_empty()
        && merge_cookies_into_session(&mut session.cookies, &cookie_updates, now)
    {
        session.saved_at = now as i64;
        let _ = write_saved_session(&session);
    }

    true
}

pub fn park_window(window: &tauri::WebviewWindow) {
    let _ = window.hide();
    if let Ok(blank_url) = ABOUT_BLANK_URL.parse() {
        let _ = window.navigate(blank_url);
    }
}

fn park_window_by_label(app: &AppHandle, label: &str) {
    if let Some(window) = app.get_webview_window(label) {
        park_window(&window);
    }
}

fn load_session_cookies() -> Vec<Cookie<'static>> {
    let session = load_saved_session();
    let now = chrono::Utc::now().timestamp() as f64;
    session
        .cookies
        .iter()
        .filter_map(|cookie| webview_cookie_from_saved(cookie, now))
        .collect()
}

fn restore_session_cookies(window: &tauri::WebviewWindow) -> usize {
    load_session_cookies()
        .into_iter()
        .filter(|cookie| window.set_cookie(cookie.clone()).is_ok())
        .count()
}

fn persist_session_and_park(app: AppHandle, label: &'static str) {
    // Cookie reads can deadlock on WebView2 when called synchronously from a navigation
    // callback. Dispatching them from a worker also lets the navigation handler return first.
    std::thread::spawn(move || {
        if let Some(window) = app.get_webview_window(label) {
            if ACCEPT_AUTH_RESULTS.load(Ordering::SeqCst) {
                let _ = save_session_cookies(&window);
            }
            park_window(&window);
        }
    });
}

async fn clear_auth_cookies(app: &AppHandle) -> Result<(), String> {
    let window = app
        .webview_windows()
        .into_iter()
        .find_map(|(label, window)| {
            (label != LOGIN_WINDOW_LABEL && label != SILENT_REFRESH_LABEL).then_some(window)
        });
    let Some(window) = window else {
        return Ok(());
    };

    // WebView2 cookie reads must not block its event thread.
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let cookies = window
            .cookies()
            .map_err(|e| format!("Failed to read authentication cookies: {e}"))?;
        for cookie in cookies {
            if cookie.domain().is_some_and(is_auth_cookie_domain) {
                window
                    .delete_cookie(cookie)
                    .map_err(|e| format!("Failed to clear authentication cookie: {e}"))?;
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("Failed to clear browser authentication state: {e}"))?
}

pub fn save_token_str(token: &str) -> Result<(), String> {
    let (exp, sub, tenant) = parse_jwt_claims(token).unwrap_or((None, None, None));
    let path = get_token_path();
    let data = serde_json::json!({
        "token": token,
        "exp": exp,
        "sub": sub,
        "tenant": tenant,
        "captured_at": chrono::Utc::now().timestamp(),
    });
    let s = serde_json::to_string_pretty(&data).map_err(|e| e.to_string())?;
    write_private_file(&path, s.as_bytes())
}

pub fn read_token() -> Result<D2lToken, String> {
    let path = get_token_path();
    if !path.exists() {
        return Err("Not logged in. Token file (~/.d2l/token.json) not found.".to_string());
    }
    let data =
        std::fs::read_to_string(&path).map_err(|e| format!("Failed to read token file: {e}"))?;
    let token: D2lToken =
        serde_json::from_str(&data).map_err(|e| format!("Invalid token format: {e}"))?;
    Ok(token)
}

pub fn logout() -> Result<(), String> {
    logout_at(&get_token_path())?;
    let session_path = get_session_path();
    if session_path.exists() {
        fs::remove_file(session_path)
            .map_err(|e| format!("Failed to delete saved browser session: {e}"))?;
    }
    Ok(())
}

pub fn logout_at(path: &std::path::Path) -> Result<(), String> {
    if path.exists() {
        std::fs::remove_file(path).map_err(|e| format!("Failed to delete token file: {e}"))?;
    }
    Ok(())
}

pub fn is_token_expired(token: &D2lToken) -> bool {
    if let Some(exp) = token.exp {
        let now = chrono::Utc::now().timestamp() as f64;
        now >= (exp - 180.0)
    } else {
        true
    }
}

pub fn is_authenticated_and_valid(min_remaining_seconds: f64) -> bool {
    if let Ok(token) = read_token() {
        if let Some(exp) = token.exp {
            let now = chrono::Utc::now().timestamp() as f64;
            return now + min_remaining_seconds < exp;
        }
    }
    false
}

static REFRESH_LOCK: Mutex<()> = Mutex::const_new(());
static ACCEPT_AUTH_RESULTS: AtomicBool = AtomicBool::new(true);
static TOKEN_CAPTURE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub async fn logout_and_clear(app: &AppHandle) -> Result<(), String> {
    let _refresh_guard = REFRESH_LOCK.lock().await;
    ACCEPT_AUTH_RESULTS.store(false, Ordering::SeqCst);

    park_window_by_label(app, LOGIN_WINDOW_LABEL);
    park_window_by_label(app, SILENT_REFRESH_LABEL);

    let cookie_result = clear_auth_cookies(app).await;
    let file_result = logout();
    file_result?;
    cookie_result
}

fn handle_auth_navigation(app: &AppHandle, label: &'static str, url: &tauri::Url) -> bool {
    if url.host_str() != Some("ufora.ugent.be") || url.path() != "/__auth_done" {
        return true;
    }

    let token = url
        .query_pairs()
        .find_map(|(key, value)| (key == "token").then(|| value.into_owned()));
    let Some(token) = token else {
        return false;
    };

    if ACCEPT_AUTH_RESULTS.load(Ordering::SeqCst)
        && token_has_minimum_lifetime(&token, MIN_CAPTURE_LIFETIME_SECONDS)
        && save_token_str(&token).is_ok()
    {
        TOKEN_CAPTURE_SEQUENCE.fetch_add(1, Ordering::SeqCst);
        let _ = app.emit("auth-status-changed", true);
        let _ = crate::tray::update_tray_menu(app);
        persist_session_and_park(app.clone(), label);
    }

    false
}

/// Renew the Brightspace access token cleanly without leaking macOS `TaoWindow` instances.
///
/// Routine renewals first attempt a direct HTTP refresh via `reqwest` using saved `ufora.ugent.be`
/// cookies (zero WebView overhead). If the Brightspace session itself has expired and requires
/// UGent/Entra SSO, a single hidden WebView window is created once and reused across refreshes.
async fn native_token_refresh(app: &AppHandle, min_remaining_seconds: f64, force: bool) -> bool {
    let _refresh_guard = REFRESH_LOCK.lock().await;

    // A concurrent caller may have completed refresh while this caller waited for the lock.
    if !force && is_authenticated_and_valid(min_remaining_seconds) {
        return true;
    }

    // Background renewal never competes with an interactive sign-in. A user-requested refresh
    // hides any visible sign-in window so the operation is deterministic and remains hidden.
    if let Some(login_window) = app.get_webview_window(LOGIN_WINDOW_LABEL) {
        if login_window.is_visible().unwrap_or(false) {
            if !force {
                return false;
            }
            park_window(&login_window);
        }
    }

    ACCEPT_AUTH_RESULTS.store(true, Ordering::SeqCst);
    let capture_sequence = TOKEN_CAPTURE_SEQUENCE.load(Ordering::SeqCst);

    if try_http_token_refresh(min_remaining_seconds).await {
        TOKEN_CAPTURE_SEQUENCE.fetch_add(1, Ordering::SeqCst);
        let _ = app.emit("auth-status-changed", true);
        let _ = crate::tray::update_tray_menu(app);
        return true;
    }

    let window = if let Some(existing) = app.get_webview_window(SILENT_REFRESH_LABEL) {
        existing
    } else {
        let blank_url: tauri::Url = ABOUT_BLANK_URL.parse().expect("about:blank is a valid URL");
        let handle_nav = app.clone();
        let Ok(built) =
            WebviewWindowBuilder::new(app, SILENT_REFRESH_LABEL, WebviewUrl::External(blank_url))
                .title("Ufora Background Refresh")
                .inner_size(400.0, 400.0)
                .visible(false)
                .background_throttling(tauri::utils::config::BackgroundThrottlingPolicy::Disabled)
                .initialization_script(FORCE_TOKEN_REFRESH_SCRIPT)
                .initialization_script(AUTO_AUTH_AND_TOKEN_SCRIPT)
                .on_navigation(move |url| {
                    handle_auth_navigation(&handle_nav, SILENT_REFRESH_LABEL, url)
                })
                .build()
        else {
            return false;
        };
        built
    };

    restore_session_cookies(&window);

    let Ok(login_url) = UFORA_HOME_URL.parse() else {
        park_window(&window);
        return false;
    };
    if window.navigate(login_url).is_err() {
        park_window(&window);
        return false;
    }

    let attempts = SILENT_REFRESH_TIMEOUT_SECONDS * 4;
    for _ in 0..attempts {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let captured_during_refresh =
            TOKEN_CAPTURE_SEQUENCE.load(Ordering::SeqCst) > capture_sequence;
        if is_authenticated_and_valid(min_remaining_seconds) && (!force || captured_during_refresh)
        {
            let _ = app.emit("auth-status-changed", true);
            let _ = crate::tray::update_tray_menu(app);
            return true;
        }
    }

    park_window_by_label(app, SILENT_REFRESH_LABEL);
    false
}

pub async fn try_native_token_refresh(app: &AppHandle, min_remaining_seconds: f64) -> bool {
    native_token_refresh(app, min_remaining_seconds, false).await
}

pub async fn refresh_session(app: &AppHandle) -> Result<(), String> {
    if native_token_refresh(app, MIN_CAPTURE_LIFETIME_SECONDS, true).await {
        Ok(())
    } else {
        Err("Could not renew the Ufora session silently. Please sign in again.".to_string())
    }
}

pub fn open_login_window(app: &AppHandle) -> Result<(), String> {
    ACCEPT_AUTH_RESULTS.store(true, Ordering::SeqCst);
    park_window_by_label(app, SILENT_REFRESH_LABEL);

    let login_url = UFORA_SSO_LOGIN_URL
        .parse()
        .map_err(|e| format!("Invalid Ufora login URL: {e}"))?;

    if let Some(win) = app.get_webview_window(LOGIN_WINDOW_LABEL) {
        if !win.is_visible().unwrap_or(false) {
            restore_session_cookies(&win);
            win.navigate(login_url).map_err(|e| e.to_string())?;
        }
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
        return Ok(());
    }

    let blank_url: tauri::Url = ABOUT_BLANK_URL.parse().map_err(|e| format!("{e}"))?;
    let handle_nav = app.clone();

    let builder =
        WebviewWindowBuilder::new(app, LOGIN_WINDOW_LABEL, WebviewUrl::External(blank_url))
            .title("Log in to UGent Ufora")
            .inner_size(760.0, 800.0)
            .center()
            .visible(false)
            .initialization_script(AUTO_AUTH_AND_TOKEN_SCRIPT)
            .on_navigation(move |url| handle_auth_navigation(&handle_nav, LOGIN_WINDOW_LABEL, url));

    let win = builder.build().map_err(|e| e.to_string())?;
    restore_session_cookies(&win);
    win.navigate(login_url).map_err(|e| e.to_string())?;
    let _ = win.show();
    let _ = win.unminimize();
    let _ = win.set_focus();
    Ok(())
}

pub fn ensure_authenticated(min_remaining_seconds: f64) -> Result<String, String> {
    let token = read_token()?;
    let Some(exp) = token.exp else {
        return Err("Session token is invalid. Please sign in again.".to_string());
    };
    let now = chrono::Utc::now().timestamp() as f64;
    if now + min_remaining_seconds >= exp {
        return Err(
            "Session expired. Please click 'Log In with UGent' to re-authenticate.".to_string(),
        );
    }
    Ok(token.token)
}

pub async fn ensure_valid_token(
    app: &AppHandle,
    min_remaining_seconds: f64,
) -> Result<String, String> {
    // 1. Return immediately if token is currently valid
    if let Ok(token) = read_token() {
        if let Some(exp) = token.exp {
            let now = chrono::Utc::now().timestamp() as f64;
            if now + min_remaining_seconds < exp {
                return Ok(token.token);
            }
        }
    }

    // 2. Token is expired or near expiry -> attempt app-owned silent renewal
    if try_native_token_refresh(app, min_remaining_seconds).await {
        if let Ok(token) = read_token() {
            if let Some(exp) = token.exp {
                let now = chrono::Utc::now().timestamp() as f64;
                if now + min_remaining_seconds < exp {
                    let _ = app.emit("auth-status-changed", true);
                    let _ = crate::tray::update_tray_menu(app);
                    return Ok(token.token);
                }
            }
        }
    }

    // 3. Silent renewal failed or unavailable:
    // Mark auth status as false and update tray, but DO NOT pop up a window during background sync!
    let _ = app.emit("auth-status-changed", false);
    let _ = crate::tray::update_tray_menu(app);
    Err("Authentication required. Please sign in with your UGent account.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_jwt_claims_decoding() {
        // Standard JWT sample: {"sub":"1234567890","name":"John Doe","iat":1516239022,"exp":1999999999,"tenantid":"ugent-test"}
        let sample = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4gRG9lIiwiaWF0IjoxNTE2MjM5MDIyLCJleHAiOjE5OTk5OTk5OTksInRlbmFudGlkIjoidWdlbnQtdGVzdCJ9.4flK_i1xR1wU40Rk9E8vG3P1_zD4jYg6Gf8Xb1v_3v8";
        let claims = parse_jwt_claims(sample);
        assert!(claims.is_some());
        let (exp, sub, tenant) = claims.unwrap();
        assert_eq!(exp, Some(1999999999.0));
        assert_eq!(sub, Some("1234567890".to_string()));
        assert_eq!(tenant, Some("ugent-test".to_string()));
        assert!(token_has_minimum_lifetime(sample, 60.0));
        assert!(!token_has_minimum_lifetime(sample, 10_000_000_000.0));

        let missing_expiry = D2lToken {
            token: "invalid".to_string(),
            exp: None,
            sub: None,
            tenant: None,
            captured_at: None,
        };
        assert!(is_token_expired(&missing_expiry));
    }

    #[test]
    fn test_auth_cookie_domain_filter_is_strict() {
        assert!(is_auth_cookie_domain("ufora.ugent.be"));
        assert!(is_auth_cookie_domain(".login.microsoftonline.com"));
        assert!(!is_auth_cookie_domain("ugent.be.example.com"));
        assert!(!is_auth_cookie_domain("microsoft.com"));
    }

    #[test]
    fn test_cli_session_cookie_schema_migrates_to_native_cookie() {
        let future = chrono::Utc::now().timestamp() as f64 + 3600.0;
        let json = serde_json::json!({
            "saved_at": chrono::Utc::now().timestamp(),
            "cookies": [{
                "name": "d2lSessionVal",
                "value": "session-secret",
                "domain": "ufora.ugent.be",
                "path": "/",
                "expires": future,
                "httpOnly": true,
                "secure": true,
                "sameSite": "None"
            }]
        });

        let session: SavedSession = serde_json::from_value(json).unwrap();
        let cookie = webview_cookie_from_saved(&session.cookies[0], future - 10.0).unwrap();
        assert_eq!(cookie.name(), "d2lSessionVal");
        assert_eq!(cookie.value(), "session-secret");
        assert_eq!(cookie.domain(), Some("ufora.ugent.be"));
        assert_eq!(cookie.path(), Some("/"));
        assert_eq!(cookie.http_only(), Some(true));
        assert_eq!(cookie.secure(), Some(true));
        assert_eq!(cookie.same_site(), Some(SameSite::None));
        assert!(webview_cookie_from_saved(&session.cookies[0], future + 10.0).is_none());
    }

    #[test]
    fn test_webview_session_cookie_round_trip_preserves_session_attributes() {
        let cookie = Cookie::build(("SimpleSAMLSessionID", "secret"))
            .domain("welkom.ugent.be")
            .path("/")
            .http_only(true)
            .secure(true)
            .same_site(SameSite::Lax)
            .build();

        let saved = saved_cookie_from_webview(&cookie).unwrap();
        assert_eq!(saved.expires, session_cookie_expiry());
        let restored =
            webview_cookie_from_saved(&saved, chrono::Utc::now().timestamp() as f64).unwrap();
        assert_eq!(restored.name(), cookie.name());
        assert_eq!(restored.value(), cookie.value());
        assert_eq!(restored.domain(), cookie.domain());
        assert_eq!(restored.http_only(), cookie.http_only());
        assert_eq!(restored.secure(), cookie.secure());
        assert_eq!(restored.same_site(), cookie.same_site());
    }

    #[test]
    fn test_logout_removes_file_safely() {
        // Must use an isolated temporary path so unit tests never touch ~/.d2l/token.json
        let test_dir = std::env::temp_dir().join(format!("ufora_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&test_dir);
        let token_path = test_dir.join("token.json");

        // 1. Should succeed if file does not exist
        assert!(!token_path.exists());
        let res1 = logout_at(&token_path);
        assert!(res1.is_ok());

        // 2. Should remove file if it exists
        std::fs::write(&token_path, "{}").unwrap();
        assert!(token_path.exists());
        let res2 = logout_at(&token_path);
        assert!(res2.is_ok());
        assert!(!token_path.exists());

        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[test]
    fn test_cookie_host_matching_and_header_building() {
        let now = 1_700_000_000.0;
        assert!(cookie_applies_to_host("ufora.ugent.be", "ufora.ugent.be"));
        assert!(cookie_applies_to_host(".ufora.ugent.be", "ufora.ugent.be"));
        assert!(!cookie_applies_to_host("ugent.be", "ufora.ugent.be"));
        assert!(!cookie_applies_to_host("welkom.ugent.be", "ufora.ugent.be"));

        let cookies = vec![
            SavedCookie {
                name: "d2lSessionVal".to_string(),
                value: "abc".to_string(),
                domain: "ufora.ugent.be".to_string(),
                path: "/".to_string(),
                expires: -1.0,
                http_only: true,
                secure: true,
                same_site: Some("None".to_string()),
            },
            SavedCookie {
                name: "expired".to_string(),
                value: "old".to_string(),
                domain: "ufora.ugent.be".to_string(),
                path: "/".to_string(),
                expires: now - 10.0,
                http_only: true,
                secure: true,
                same_site: None,
            },
            SavedCookie {
                name: "ESTSAUTHPERSISTENT".to_string(),
                value: "entra".to_string(),
                domain: "login.microsoftonline.com".to_string(),
                path: "/".to_string(),
                expires: now + 3600.0,
                http_only: true,
                secure: true,
                same_site: None,
            },
        ];

        let header = build_cookie_header_for_host(&cookies, "ufora.ugent.be", now).unwrap();
        assert_eq!(header, "d2lSessionVal=abc");
    }

    #[test]
    fn test_parse_and_merge_set_cookie_headers() {
        let now = 1_700_000_000.0;
        let parsed = parse_set_cookie_header(
            "d2lSecureSessionVal=new_val; Path=/; HttpOnly; Secure; SameSite=None; Max-Age=3600",
            UFORA_HOST,
            now,
        )
        .unwrap();
        assert_eq!(parsed.name, "d2lSecureSessionVal");
        assert_eq!(parsed.value, "new_val");
        assert_eq!(parsed.domain, "ufora.ugent.be");
        assert!(parsed.http_only);
        assert!(parsed.secure);
        assert_eq!(parsed.same_site.as_deref(), Some("None"));
        assert_eq!(parsed.expires, now + 3600.0);

        let ignored =
            parse_set_cookie_header("evil=1; Domain=evil.example.com; Path=/", UFORA_HOST, now);
        assert!(ignored.is_none());

        let mut store = vec![SavedCookie {
            name: "d2lSecureSessionVal".to_string(),
            value: "old_val".to_string(),
            domain: "ufora.ugent.be".to_string(),
            path: "/".to_string(),
            expires: -1.0,
            http_only: true,
            secure: true,
            same_site: Some("None".to_string()),
        }];
        assert!(merge_cookies_into_session(&mut store, &[parsed], now));
        assert_eq!(store.len(), 1);
        assert_eq!(store[0].value, "new_val");
    }
}
