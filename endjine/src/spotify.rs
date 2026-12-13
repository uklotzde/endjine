// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Bidirectional synchronization of playlists with Spotify.
//!
//! Uses the [Spotify Web API](https://developer.spotify.com/documentation/web-api)
//! with the Authorization Code flow with PKCE, i.e. an app with a registered
//! redirect URI is needed but no client secret. See [`playlist_sync`](crate::playlist_sync)
//! for the source-independent parts.

mod auth;
pub use self::auth::{DEFAULT_REDIRECT_PORT, Token, login, redirect_uri};

mod client;
pub use self::client::{SpotifyClient, parse_spotify_id, parse_spotify_track_uri};

mod model;

mod sync;
pub use self::sync::{SpotifySyncOutcome, SpotifySyncParams, sync_spotify_playlist};
