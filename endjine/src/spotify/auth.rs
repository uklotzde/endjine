// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Authorization with the Authorization Code flow with PKCE.
//!
//! No client secret is needed. The redirect URI must be registered
//! for the app in the Spotify developer dashboard, e.g.
//! `http://127.0.0.1:8888/callback`.

use std::{path::Path, time::Duration};

use anyhow::{Context as _, anyhow, bail, ensure};
use data_encoding::BASE64URL_NOPAD;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};

use crate::{
    UnixTimestamp,
    json_file::{read_json_file, write_private_json_file},
};

const AUTHORIZE_URL: &str = "https://accounts.spotify.com/authorize";
const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";

/// Scopes for reading and modifying the user's playlists and for reading the liked tracks.
const SCOPES: &str = "playlist-read-private playlist-read-collaborative playlist-modify-private playlist-modify-public user-library-read";

/// Default port of the redirect URI.
pub const DEFAULT_REDIRECT_PORT: u16 = 8888;

const REDIRECT_PATH: &str = "/callback";

/// Maximum time to wait for the authorization in the browser.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

/// Access and refresh token.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Token {
    /// The client id of the app that has been authorized.
    pub client_id: String,

    pub access_token: String,

    pub refresh_token: String,

    /// Expiration time of the access token in seconds since the Unix epoch.
    pub expires_at: u64,

    #[serde(default)]
    pub scope: String,
}

impl Token {
    /// Loads a token from a file.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        read_json_file(path)?.ok_or_else(|| {
            anyhow!(
                "no Spotify token found in \"{}\", please log in first",
                path.display()
            )
        })
    }

    /// Saves a token into a file that is only accessible by the owner.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        write_private_json_file(path, self)
    }

    /// Checks if the access token expires within the given duration.
    #[must_use]
    pub fn expires_within(&self, duration: Duration) -> bool {
        unix_time_secs().saturating_add(duration.as_secs()) >= self.expires_at
    }

    fn from_response(
        client_id: &str,
        response: TokenResponse,
        previous: Option<&Self>,
    ) -> anyhow::Result<Self> {
        let TokenResponse {
            access_token,
            refresh_token,
            expires_in,
            scope,
        } = response;
        // The refresh token is only returned if it has been rotated.
        let refresh_token = refresh_token
            .or_else(|| previous.map(|previous| previous.refresh_token.clone()))
            .context("missing refresh token")?;
        let scope = scope
            .or_else(|| previous.map(|previous| previous.scope.clone()))
            .unwrap_or_default();
        Ok(Self {
            client_id: client_id.to_owned(),
            access_token,
            refresh_token,
            expires_at: unix_time_secs().saturating_add(expires_in),
            scope,
        })
    }
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    expires_in: u64,
    #[serde(default)]
    scope: Option<String>,
}

/// Timeout of HTTP requests.
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Creates the HTTP client for all requests.
pub(crate) fn http_client() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("endjine/", env!("CARGO_PKG_VERSION")))
        .timeout(HTTP_TIMEOUT)
        .build()
        .context("create HTTP client")
}

fn unix_time_secs() -> u64 {
    UnixTimestamp::now()
        .seconds_since_epoch_origin
        .try_into()
        .unwrap_or_default()
}

fn random_url_safe_string(byte_count: usize) -> anyhow::Result<String> {
    let mut bytes = vec![0; byte_count];
    getrandom::fill(&mut bytes).map_err(|err| anyhow!("generate random bytes: {err}"))?;
    Ok(BASE64URL_NOPAD.encode(&bytes))
}

fn code_challenge(code_verifier: &str) -> String {
    BASE64URL_NOPAD.encode(&Sha256::digest(code_verifier.as_bytes()))
}

/// The redirect URI for the given port.
#[must_use]
pub fn redirect_uri(port: u16) -> String {
    format!("http://127.0.0.1:{port}{REDIRECT_PATH}")
}

/// Authorizes the app interactively.
///
/// Listens on the loopback interface for the redirect after the user has
/// authorized the app in the browser. `open_url` receives the authorization
/// URL that needs to be opened in the browser.
pub async fn login(
    client_id: &str,
    redirect_port: u16,
    open_url: impl FnOnce(&str),
) -> anyhow::Result<Token> {
    let http = http_client()?;
    let redirect_uri = redirect_uri(redirect_port);
    let code_verifier = random_url_safe_string(64)?;
    let state = random_url_safe_string(16)?;
    let mut authorize_url = Url::parse(AUTHORIZE_URL)?;
    authorize_url
        .query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("code_challenge_method", "S256")
        .append_pair("code_challenge", &code_challenge(&code_verifier))
        .append_pair("scope", SCOPES)
        .append_pair("state", &state);

    // Listen before opening the URL to not miss the redirect.
    let listener = TcpListener::bind(("127.0.0.1", redirect_port))
        .await
        .with_context(|| format!("listen on port {redirect_port}"))?;
    open_url(authorize_url.as_str());

    let code = tokio::time::timeout(LOGIN_TIMEOUT, receive_authorization_code(&listener, &state))
        .await
        .context("timed out waiting for authorization")??;

    let response = request_token(
        &http,
        &[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("client_id", client_id),
            ("code_verifier", code_verifier.as_str()),
        ],
    )
    .await?;
    Token::from_response(client_id, response, None)
}

/// Refreshes the access token.
pub(crate) async fn refresh_token(http: &reqwest::Client, token: &Token) -> anyhow::Result<Token> {
    let response = request_token(
        http,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", token.refresh_token.as_str()),
            ("client_id", token.client_id.as_str()),
        ],
    )
    .await
    .context("refresh token")?;
    Token::from_response(&token.client_id, response, Some(token))
}

async fn request_token(
    http: &reqwest::Client,
    form: &[(&str, &str)],
) -> anyhow::Result<TokenResponse> {
    let response = http
        .post(TOKEN_URL)
        .form(form)
        .send()
        .await
        .context("request token")?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        bail!("token request failed with status {status}: {body}");
    }
    response.json().await.context("parse token response")
}

/// Maximum time to wait for the request line of a connection.
///
/// Browsers open speculative connections that never send a request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Waits for the redirect and returns the authorization code.
///
/// Connections are handled concurrently, so that idle or failing
/// connections do not block the actual redirect.
async fn receive_authorization_code(listener: &TcpListener, state: &str) -> anyhow::Result<String> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted.context("accept connection")?;
                connections.spawn(handle_connection(stream, state.to_owned()));
            }
            Some(joined) = connections.join_next() => {
                if let Ok(Some(result)) = joined {
                    return result;
                }
            }
        }
    }
}

/// Handles a single connection.
///
/// Returns `None` if the connection did not carry the redirect.
async fn handle_connection(mut stream: TcpStream, state: String) -> Option<anyhow::Result<String>> {
    let request = match tokio::time::timeout(REQUEST_TIMEOUT, read_request_line(&mut stream)).await
    {
        Ok(Ok(request)) => request,
        Ok(Err(err)) => {
            log::debug!("Failed to read request: {err}");
            return None;
        }
        Err(_) => {
            log::debug!("Timed out reading request");
            return None;
        }
    };
    let target = request
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("GET "))
        .and_then(|line| line.split(' ').next())?;
    let Ok(url) = Url::parse(&format!("http://127.0.0.1{target}")) else {
        // E.g. a request from a scanner, wait for the actual redirect.
        respond(&mut stream, "400 Bad Request", "Bad request").await;
        return None;
    };
    if url.path() != REDIRECT_PATH {
        // E.g. a request for the favicon.
        respond(&mut stream, "404 Not Found", "Not found").await;
        return None;
    }
    let param = |name: &str| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    if param("state").as_deref() != Some(state.as_str()) {
        // E.g. a reloaded redirect of a previous login attempt,
        // wait for the redirect of this attempt.
        log::warn!("Ignoring authorization response with mismatching state");
        respond(
            &mut stream,
            "400 Bad Request",
            "Outdated authorization response. Please use the current login link.",
        )
        .await;
        return None;
    }
    let result = if let Some(error) = param("error") {
        Err(anyhow!("authorization failed: {error}"))
    } else {
        param("code").context("authorization failed: missing code")
    };
    let message = if result.is_ok() {
        "Authorization succeeded. You can close this window now."
    } else {
        "Authorization failed. See the terminal for details."
    };
    respond(&mut stream, "200 OK", message).await;
    Some(result)
}

/// Reads until the end of the request line.
async fn read_request_line(stream: &mut TcpStream) -> std::io::Result<String> {
    let mut buffer = vec![0; 8192];
    let mut len = 0;
    while !buffer[..len].contains(&b'\n') && len < buffer.len() {
        let read = stream.read(&mut buffer[len..]).await?;
        if read == 0 {
            break;
        }
        len += read;
    }
    Ok(String::from_utf8_lossy(&buffer[..len]).into_owned())
}

async fn respond(stream: &mut TcpStream, status: &str, message: &str) {
    let body = format!("<!DOCTYPE html><html><body><p>{message}</p></body></html>");
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}",
        len = body.len()
    );
    // Errors are irrelevant, the browser only displays the result.
    if let Err(err) = stream.write_all(response.as_bytes()).await {
        log::debug!("Failed to send response: {err}");
    }
    if let Err(err) = stream.shutdown().await {
        log::debug!("Failed to close connection: {err}");
    }
}

/// Checks that the token grants all required scopes.
pub(crate) fn ensure_scopes(token: &Token) -> anyhow::Result<()> {
    let granted = token.scope.split(' ').collect::<Vec<_>>();
    let missing = SCOPES
        .split(' ')
        .filter(|scope| !granted.contains(scope))
        .collect::<Vec<_>>();
    ensure!(
        missing.is_empty(),
        "missing scopes {missing:?}, please log in again"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_code_challenge() {
        // Example from RFC 7636, appendix B.
        assert_eq!(
            code_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn random_strings_are_url_safe() {
        let verifier = random_url_safe_string(64).unwrap();
        // Between 43 and 128 characters as required by RFC 7636.
        assert_eq!(verifier.len(), 86);
        assert!(
            verifier
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
    }
}
