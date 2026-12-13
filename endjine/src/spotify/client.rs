// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Client for the Spotify Web API.

use std::{path::PathBuf, time::Duration};

use anyhow::{Context as _, bail};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde::{Serialize, de::DeserializeOwned};
use tokio::sync::Mutex;

use super::{
    auth::{Token, ensure_scopes, http_client, refresh_token},
    model::{Paging, Playlist, PlaylistItem, SearchResponse, SnapshotResponse, Track},
};

const API_BASE_URL: &str = "https://api.spotify.com/v1";

/// Maximum number of items per request for modifying playlists.
pub(crate) const MAX_ITEMS_PER_REQUEST: usize = 100;

/// Maximum number of items per page when reading playlists.
const PLAYLIST_ITEMS_PAGE_SIZE: usize = 100;

/// Fields of a playlist item that are deserialized, see [`PlaylistItem`].
///
/// Both the item and its deprecated alias are requested.
const PLAYLIST_ITEM_FIELDS: &str = concat!(
    "is_local,",
    "item(type,uri,name,duration_ms,is_local,external_ids(isrc),artists(name),album(name),linked_from(uri)),",
    "track(type,uri,name,duration_ms,is_local,external_ids(isrc),artists(name),album(name),linked_from(uri))",
);

/// Maximum number of search results.
const MAX_SEARCH_LIMIT: usize = 10;

/// Refresh the access token if it expires within this duration.
const TOKEN_REFRESH_MARGIN: Duration = Duration::from_secs(60);

/// Maximum number of retries for rate-limited or failed requests.
const MAX_RETRIES: u32 = 5;

/// Upper bound for waiting until a rate-limited request is retried.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(120);

/// Client for the Spotify Web API.
///
/// Refreshes the access token when needed and stores it. Requests
/// can be sent concurrently.
#[derive(Debug)]
pub struct SpotifyClient {
    http: reqwest::Client,
    token: Mutex<Token>,
    token_path: PathBuf,
}

impl SpotifyClient {
    /// Creates a client with the token stored in a file.
    pub fn new(token_path: PathBuf) -> anyhow::Result<Self> {
        let http = http_client()?;
        let token = Token::load(&token_path)?;
        ensure_scopes(&token)?;
        Ok(Self {
            http,
            token: Mutex::new(token),
            token_path,
        })
    }

    /// Returns a valid access token.
    ///
    /// The token is refreshed if it expires soon or if it equals the
    /// `rejected` token. Concurrent requests wait for a single refresh.
    async fn access_token(&self, rejected: Option<&str>) -> anyhow::Result<String> {
        let mut token = self.token.lock().await;
        if token.expires_within(TOKEN_REFRESH_MARGIN)
            || rejected.is_some_and(|rejected| rejected == token.access_token)
        {
            log::debug!("Refreshing Spotify access token");
            *token = refresh_token(&self.http, &token).await?;
            token.save(&self.token_path)?;
        }
        Ok(token.access_token.clone())
    }

    /// Sends a request with retries.
    ///
    /// Retries after the access token has expired, the request has been
    /// rate-limited, or the connection could not be established. Only
    /// `idempotent` requests are also retried after timeouts and server
    /// errors, because the server might have applied them anyway.
    async fn send(
        &self,
        idempotent: bool,
        build: impl Fn(&reqwest::Client) -> RequestBuilder,
    ) -> anyhow::Result<Response> {
        let mut retries = 0;
        // Only one refresh after a rejected token, a proactive refresh
        // before the expiry must not prevent a refresh after a 401.
        let mut rejected = None;
        let mut refreshed_after_unauthorized = false;
        loop {
            let access_token = self.access_token(rejected.take().as_deref()).await?;
            let response = build(&self.http).bearer_auth(&access_token).send().await;
            let response = match response {
                Ok(response) => response,
                Err(err)
                    if retries < MAX_RETRIES
                        && (err.is_connect() || (idempotent && err.is_timeout())) =>
                {
                    retries += 1;
                    let delay = backoff(retries);
                    log::warn!("Request failed, retrying in {delay:?}: {err}");
                    tokio::time::sleep(delay).await;
                    continue;
                }
                Err(err) => return Err(err).context("send request"),
            };
            let status = response.status();
            if status.is_success() {
                return Ok(response);
            }
            if status == StatusCode::UNAUTHORIZED && !refreshed_after_unauthorized {
                rejected = Some(access_token);
                refreshed_after_unauthorized = true;
                continue;
            }
            if retries < MAX_RETRIES
                && (status == StatusCode::TOO_MANY_REQUESTS
                    || (idempotent && status.is_server_error()))
            {
                retries += 1;
                let delay = retry_after(&response).unwrap_or_else(|| backoff(retries));
                log::warn!("Request failed with status {status}, retrying in {delay:?}");
                tokio::time::sleep(delay).await;
                continue;
            }
            let url = response.url().clone();
            let body = response.text().await.unwrap_or_default();
            bail!(
                "request {url} failed with status {status}: {body}",
                url = url.path()
            );
        }
    }

    async fn get<T: DeserializeOwned>(&self, url: &str) -> anyhow::Result<T> {
        self.send(true, |http| http.get(url))
            .await?
            .json()
            .await
            .context("parse response")
    }

    /// Sends a request with a JSON body.
    ///
    /// Only `idempotent` requests are retried after ambiguous failures.
    async fn send_json<B: Serialize, T: DeserializeOwned>(
        &self,
        method: Method,
        url: &str,
        body: &B,
        idempotent: bool,
    ) -> anyhow::Result<T> {
        self.send(idempotent, |http| {
            http.request(method.clone(), url).json(body)
        })
        .await?
        .json()
        .await
        .context("parse response")
    }

    /// Fetches the metadata of a playlist.
    pub(crate) async fn playlist(&self, playlist_id: &str) -> anyhow::Result<Playlist> {
        let url = format!("{API_BASE_URL}/playlists/{playlist_id}?fields=name,snapshot_id");
        self.get(&url).await.context("get playlist")
    }

    /// Fetches all items of a playlist in order.
    pub(crate) async fn playlist_items(
        &self,
        playlist_id: &str,
    ) -> anyhow::Result<Vec<PlaylistItem>> {
        let mut items = Vec::new();
        let mut next = Some(format!(
            "{API_BASE_URL}/playlists/{playlist_id}/items?limit={PLAYLIST_ITEMS_PAGE_SIZE}&additional_types=track,episode&market=from_token&fields=next,items({PLAYLIST_ITEM_FIELDS})"
        ));
        while let Some(url) = next {
            let page: Paging<PlaylistItem> = self.get(&url).await.context("get playlist items")?;
            items.extend(page.items);
            next = page.next;
        }
        Ok(items)
    }

    /// Searches for tracks.
    ///
    /// Returns at most [`MAX_SEARCH_LIMIT`] tracks.
    pub(crate) async fn search_tracks(&self, query: &str) -> anyhow::Result<Vec<Track>> {
        let limit = MAX_SEARCH_LIMIT.to_string();
        let response: SearchResponse = self
            .send(true, |http| {
                http.get(format!("{API_BASE_URL}/search")).query(&[
                    ("q", query),
                    ("type", "track"),
                    ("limit", &limit),
                    ("market", "from_token"),
                ])
            })
            .await
            .context("search tracks")?
            .json()
            .await
            .context("parse search response")?;
        Ok(response.tracks.items.into_iter().flatten().collect())
    }

    /// Inserts items into a playlist.
    ///
    /// Returns the new snapshot id.
    pub(crate) async fn add_items(
        &self,
        playlist_id: &str,
        uris: &[String],
        position: usize,
    ) -> anyhow::Result<String> {
        #[derive(Serialize)]
        struct Body<'a> {
            uris: &'a [String],
            position: usize,
        }
        debug_assert!(uris.len() <= MAX_ITEMS_PER_REQUEST);
        let url = format!("{API_BASE_URL}/playlists/{playlist_id}/items");
        let response: SnapshotResponse = self
            // Retrying might insert the items twice.
            .send_json(Method::POST, &url, &Body { uris, position }, false)
            .await
            .context("add playlist items")?;
        Ok(response.snapshot_id)
    }

    /// Removes all occurrences of items from a playlist.
    ///
    /// Returns the new snapshot id.
    pub(crate) async fn remove_items(
        &self,
        playlist_id: &str,
        uris: &[String],
        snapshot_id: &str,
    ) -> anyhow::Result<String> {
        #[derive(Serialize)]
        struct Item<'a> {
            uri: &'a str,
        }
        #[derive(Serialize)]
        struct Body<'a> {
            items: Vec<Item<'a>>,
            snapshot_id: &'a str,
        }
        debug_assert!(uris.len() <= MAX_ITEMS_PER_REQUEST);
        let url = format!("{API_BASE_URL}/playlists/{playlist_id}/items");
        let body = Body {
            items: uris.iter().map(|uri| Item { uri }).collect(),
            snapshot_id,
        };
        let response: SnapshotResponse = self
            // Removing all occurrences again has no effect.
            .send_json(Method::DELETE, &url, &body, true)
            .await
            .context("remove playlist items")?;
        Ok(response.snapshot_id)
    }

    /// Moves a range of consecutive items within a playlist.
    ///
    /// Both positions refer to the playlist before the move.
    /// Returns the new snapshot id.
    pub(crate) async fn move_items(
        &self,
        playlist_id: &str,
        range_start: usize,
        range_length: usize,
        insert_before: usize,
        snapshot_id: &str,
    ) -> anyhow::Result<String> {
        #[derive(Serialize)]
        struct Body<'a> {
            range_start: usize,
            insert_before: usize,
            range_length: usize,
            snapshot_id: &'a str,
        }
        let url = format!("{API_BASE_URL}/playlists/{playlist_id}/items");
        let body = Body {
            range_start,
            insert_before,
            range_length,
            snapshot_id,
        };
        let response: SnapshotResponse = self
            // Retrying might move the item twice.
            .send_json(Method::PUT, &url, &body, false)
            .await
            .context("reorder playlist items")?;
        Ok(response.snapshot_id)
    }
}

fn backoff(retries: u32) -> Duration {
    Duration::from_secs(1 << retries.min(6))
}

fn retry_after(response: &Response) -> Option<Duration> {
    let secs = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(Duration::from_secs(secs.saturating_add(1)).min(MAX_RETRY_AFTER))
}

/// Extracts the id from a Spotify URI, URL, or plain id.
///
/// Accepts `spotify:<kind>:<id>`, `https://open.spotify.com/<kind>/<id>`
/// with optional query parameters, or the plain id.
pub fn parse_spotify_id(input: &str, kind: &str) -> anyhow::Result<String> {
    let input = input.trim();
    let id = if let Some(rest) = input.strip_prefix("spotify:") {
        let Some(id) = rest
            .strip_prefix(kind)
            .and_then(|rest| rest.strip_prefix(':'))
        else {
            bail!("not a Spotify {kind} URI: \"{input}\"");
        };
        id.to_owned()
    } else if input.starts_with("https://") || input.starts_with("http://") {
        let url = reqwest::Url::parse(input).context("parse URL")?;
        let mut segments = url.path_segments().into_iter().flatten();
        // Skip an optional locale prefix, e.g. "/intl-de/track/...".
        let mut segment = segments.next();
        if segment.is_some_and(|segment| segment.starts_with("intl-")) {
            segment = segments.next();
        }
        if segment != Some(kind) {
            bail!("not a Spotify {kind} URL: \"{input}\"");
        }
        segments.next().unwrap_or_default().to_owned()
    } else {
        input.to_owned()
    };
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
        bail!("invalid Spotify {kind} id \"{id}\"");
    }
    Ok(id)
}

/// Converts a track URI, URL, or id into a track URI.
pub fn parse_spotify_track_uri(input: &str) -> anyhow::Result<String> {
    parse_spotify_id(input, "track").map(|id| format!("spotify:track:{id}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ids() {
        for input in [
            "37i9dQZF1DXcBWIGoYBM5M",
            "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M",
            "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M?si=abc",
            "https://open.spotify.com/intl-de/playlist/37i9dQZF1DXcBWIGoYBM5M",
        ] {
            assert_eq!(
                parse_spotify_id(input, "playlist").unwrap(),
                "37i9dQZF1DXcBWIGoYBM5M",
                "{input}"
            );
        }
        assert!(parse_spotify_id("spotify:track:abc", "playlist").is_err());
        assert!(parse_spotify_id("https://open.spotify.com/track/abc", "playlist").is_err());
        assert!(parse_spotify_id("a/b", "playlist").is_err());
        assert_eq!(
            parse_spotify_track_uri("https://open.spotify.com/track/abc").unwrap(),
            "spotify:track:abc"
        );
    }
}
