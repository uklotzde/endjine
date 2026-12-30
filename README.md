<!-- SPDX-FileCopyrightText: The endjine authors -->
<!-- SPDX-License-Identifier: MPL-2.0 -->

# endjine

[![crates.io](https://img.shields.io/crates/v/endjine.svg)](https://crates.io/crates/endjine)
[![Docs](https://docs.rs/endjine/badge.svg)](https://docs.rs/endjine)
[![Dependencies](https://deps.rs/repo/github/uklotzde/endjine/status.svg)](https://deps.rs/repo/github/uklotzde/endjine)
[![Testing](https://github.com/uklotzde/endjine/actions/workflows/test.yaml/badge.svg)](https://github.com/uklotzde/endjine/actions/workflows/test.yaml)
[![License: MPL 2.0](https://img.shields.io/badge/License-MPL_2.0-blue.svg)](https://opensource.org/licenses/MPL-2.0)

A Rust crate for managing the [Engine DJ](https://enginedj.com/) library database.

## Development

### Getting Started

1. [Install Rust](https://www.rust-lang.org/tools/install)
2. Install Python as a prerequisite for [pre-commit](https://pre-commit.com/)
3. `cargo install just`
4. `git clone --origin upstream git@github.com:uklotzde/endjine.git`
5. `cd endjine`
6. `just setup`
7. `just`

If you plan to contribute then fork this repo on GitHub and add your fork as a remote named
`origin`.

## CLI

See the `endjine-cli/` directory for a simple CLI to perform basic tasks.

```shell
cargo run -p endjine-cli -- --help
```

All modifying tasks are considered as experimental. Always keep a backup of the original database
file!

### Spotify synchronization

Bidirectional synchronization of playlists with Spotify requires the feature `spotify`:

```shell
cargo run -p endjine-cli --features spotify -- spotify --help
```

1. Create an app in the [Spotify developer dashboard](https://developer.spotify.com/dashboard) with
   the redirect URI `http://127.0.0.1:8888/callback`.
2. `endjine spotify login --client-id <client id>`
3. `endjine --db-file <m.db> spotify sync --playlist-path "Parent;Child" --spotify-playlist <URL> --initial union --dry-run`
   reports what would be changed. Close Engine DJ and omit `--dry-run` to apply the changes. The
   database is locked while applying them, which fails if another application is accessing it.
4. Tracks without a counterpart on the other side remain in place and are listed in the report. Pair
   them with `endjine spotify map --local <file> --spotify <URL>` or exclude them with `--ignore`.
   Both commands need the same `--music-dir`, if any.

Subsequent synchronizations merge the additions, removals, and reordering of both sides since the
previous synchronization. The source-independent parts are available with the feature
`playlist-sync`.

When a local track is added to the Spotify playlist, versions that you have already liked on Spotify
are preferred over equally suitable versions, even if another version has the same ISRC or a closer
duration. Tracks that are already in the Spotify playlist or have been mapped before are not
replaced. This needs an additional permission: run `endjine spotify login` again if missing scopes
are reported.

Limitations:

- Apps in development mode only have access to the playlists that are owned by the user who logged
  in. Collaborative or followed playlists appear empty.
- Local files, podcast episodes, and unavailable items in a Spotify playlist are never paired. They
  remain in place and are reported as unsupported. Unavailable items cannot be removed through the
  Spotify API.
- Engine DJ playlists cannot contain a track twice. Duplicates in the Spotify playlist are removed,
  keeping the first occurrence, and listed in the report.
- Tracks are matched by their title and artists, and by their ISRC if the tags of the local audio
  file contain one (also multiple or iTunes-style ISRCs). The duration is only used for choosing
  among equally similar tracks, and a match without a shared ISRC whose duration differs by 45 s or
  more is not accepted automatically but reported as ambiguous. Titles with differing numbers like
  "No. 1" and "No. 2" do not match, and neither do different versions like "Song" and "Song (Live)"
  or "Song - Extended Mix", unless both share an ISRC. Suffixes like "Radio Edit" or "Album Version"
  are always ignored. With `--versions lenient` the suffix "Long Version" is also ignored, with a
  lower score. Such matches are kept as mappings until removed with `spotify map --unmap`. A local
  track without a title is matched by its file name.

## Naming

A phonetic wordplay and merge of the two words "Engine" and "DJ".

## License

Licensed under the Mozilla Public License 2.0 (MPL-2.0) (see [MPL-2.0.txt](LICENSES/MPL-2.0.txt) or
<https://www.mozilla.org/MPL/2.0/>).

Permissions of this copyleft license are conditioned on making available source code of licensed
files and modifications of those files under the same license (or in certain cases, one of the GNU
licenses). Copyright and license notices must be preserved. Contributors provide an express grant of
patent rights. However, a larger work using the licensed work may be distributed under different
terms and without source code for files added in the larger work.

### Contribution

Any contribution intentionally submitted for inclusion in the work by you shall be licensed under
the Mozilla Public License 2.0 (MPL-2.0).

It is required to add the following header with the corresponding
[SPDX short identifier](https://spdx.dev/ids/) to the top of each file:

```rust
// SPDX-License-Identifier: MPL-2.0
```
