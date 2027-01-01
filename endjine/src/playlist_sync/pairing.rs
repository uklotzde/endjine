// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Pairing of the tracks of a local and a remote playlist.

use std::{
    cell::{Cell, OnceCell},
    collections::{HashMap, HashSet},
    fmt,
    time::Duration,
};

use anyhow::Context as _;
use futures_util::{StreamExt as _, stream};
use sqlx::SqlitePool;

use crate::{OriginTrackRef, TrackFileResolver};

use super::{
    CurrentKey, LocalLibrary, LocalPlaylistItem, LocalTrack, Mapping, MappingStore, MatchOutcome,
    MatchScore, MatchThresholds, PairKey, ReportCandidate, ReportTrack, SideItem, SideKey,
    SyncReport, SyncState, TrackMetadata, UnpairedReason, UnpairedTrack, VersionMatching,
    isrc::LocalIsrcs, load_local_tracks, score_candidates, select_best_preferred,
    select_best_scored,
};

/// Maximum number of concurrent searches of the remote service.
const MAX_CONCURRENT_SEARCHES: usize = 4;

/// Maximum number of audio files that are read concurrently.
const MAX_CONCURRENT_ISRC_READS: usize = 8;

/// Maximum number of remote tracks that are matched with the local library
/// concurrently. Each of them reads the ISRCs of multiple candidates.
const MAX_CONCURRENT_LIBRARY_MATCHES: usize = 2;

/// Pairing status of a playlist entry.
pub(crate) enum Status {
    /// Not paired yet.
    Pending,
    Paired(PairKey),
    Ignored,
    /// Not paired, but might still be paired by a mapping.
    Unpaired(UnpairedTrack),
}

impl Status {
    /// Checks if the entry might still be paired.
    const fn is_open(&self) -> bool {
        matches!(self, Self::Pending | Self::Unpaired(_))
    }

    const fn pair(&self) -> Option<&PairKey> {
        match self {
            Self::Paired(pair) => Some(pair),
            _ => None,
        }
    }

    /// Pairs or ignores an open entry according to its mapping.
    fn apply_mapping(&mut self, mapping: Option<&Mapping>) {
        let Some(mapping) = mapping.filter(|_| self.is_open()) else {
            return;
        };
        if mapping.is_ignored() {
            *self = Self::Ignored;
        } else if let Some(pair) = mapping.pair() {
            *self = Self::Paired(pair);
        }
    }
}

/// An entry of the local playlist.
pub(crate) struct LocalEntry {
    pub item: LocalPlaylistItem,
    pub key: String,
    pub status: Status,
    /// Lazily prepared for matching.
    metadata: OnceCell<TrackMetadata>,
}

impl LocalEntry {
    #[must_use]
    pub(crate) fn new(item: LocalPlaylistItem) -> Self {
        Self {
            key: item.key(),
            item,
            status: Status::Pending,
            metadata: OnceCell::new(),
        }
    }

    const fn track(&self) -> Option<&LocalTrack> {
        match &self.item {
            LocalPlaylistItem::Track(track) => Some(track),
            LocalPlaylistItem::Missing(_) => None,
        }
    }

    /// The metadata of a track for matching, including its cached ISRC.
    ///
    /// The ISRC must have been read before.
    fn metadata(&self, isrcs: &LocalIsrcs<'_>) -> Option<&TrackMetadata> {
        let track = self.track()?;
        Some(
            self.metadata
                .get_or_init(|| track.metadata(isrcs.cached(track).as_deref())),
        )
    }
}

/// A unique entry of the remote playlist.
pub(crate) struct RemoteEntry<K> {
    pub key: K,
    /// Only for synchronizable tracks.
    pub metadata: Option<TrackMetadata>,
    pub report: ReportTrack,
    pub status: Status,
}

impl<K: SideKey> RemoteEntry<K> {
    /// The remote key in pairs and the metadata of a synchronizable track.
    pub(crate) fn track(&self) -> Option<(&str, &TrackMetadata)> {
        Some((self.key.pair_key()?, self.metadata.as_ref()?))
    }
}

/// Both playlists during pairing.
pub(crate) struct Entries<K> {
    pub local: Vec<LocalEntry>,
    pub remote: Vec<RemoteEntry<K>>,
}

impl<K: SideKey> Entries<K> {
    /// Pairs or ignores open entries according to their mappings.
    fn apply_mappings(&mut self, mappings: &MappingStore) {
        for entry in &mut self.local {
            if entry.track().is_some() {
                entry
                    .status
                    .apply_mapping(mappings.find_by_local(&entry.key));
            }
        }
        for entry in &mut self.remote {
            if let Some((id, _)) = entry.track() {
                let mapping = mappings.find_by_remote(id);
                entry.status.apply_mapping(mapping);
            }
        }
    }

    /// The items of the local playlist for planning.
    pub(crate) fn local_items(&self) -> Vec<SideItem<String>> {
        side_items(self.local.iter().map(|entry| (&entry.key, &entry.status)))
    }

    /// The items of the remote playlist for planning.
    pub(crate) fn remote_items(&self) -> Vec<SideItem<K>> {
        side_items(self.remote.iter().map(|entry| (&entry.key, &entry.status)))
    }

    /// Resolves the keys of local tracks.
    ///
    /// Tracks that are not contained in the local playlist are looked up
    /// in the library.
    pub(crate) fn local_track_refs(
        &self,
        keys: &[String],
        library: &LocalLibrary,
    ) -> anyhow::Result<Vec<OriginTrackRef>> {
        // Reversed to keep the first entry of duplicate keys.
        let playlist_refs = self
            .local
            .iter()
            .rev()
            .map(|entry| (entry.key.as_str(), entry.item.track_ref()))
            .collect::<HashMap<_, _>>();
        keys.iter()
            .map(|key| {
                playlist_refs
                    .get(key.as_str())
                    .copied()
                    .or_else(|| library.track_ref(key))
                    .with_context(|| format!("unknown local track \"{key}\""))
            })
            .collect()
    }

    /// Adds the unpaired and ignored entries to the report.
    pub(crate) fn fill_report(self, report: &mut SyncReport) {
        for entry in self.local {
            match entry.status {
                Status::Ignored => report.local_ignored += 1,
                Status::Unpaired(unpaired) => report.local_unpaired.push(unpaired),
                Status::Pending | Status::Paired(_) => (),
            }
        }
        for entry in self.remote {
            match entry.status {
                Status::Ignored => report.remote_ignored += 1,
                Status::Unpaired(unpaired) => report.remote_unpaired.push(unpaired),
                Status::Pending => report
                    .remote_unpaired
                    .push(UnpairedTrack::new(entry.report, UnpairedReason::NotFound)),
                Status::Paired(_) => (),
            }
        }
    }
}

fn side_items<'a, K: SideKey + 'a>(
    entries: impl Iterator<Item = (&'a K, &'a Status)>,
) -> Vec<SideItem<K>> {
    entries
        .map(|(key, status)| match status.pair() {
            Some(pair) => SideItem::Paired(pair.clone()),
            None if key.is_unknown() => SideItem::Unknown(key.clone()),
            None => SideItem::Unpaired(key.clone()),
        })
        .collect()
}

/// A track that has been found by searching the remote service.
pub(crate) struct RemoteCandidate {
    /// The remote key of the track in pairs.
    pub id: String,
    pub metadata: TrackMetadata,
    pub report: ReportTrack,
}

/// The original tags of a local track for text queries.
///
/// Normalized metadata is only suitable for matching, e.g. because
/// it lacks punctuation and might split artist names like "AC/DC".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SearchTerms {
    pub title: String,
    pub artist: Option<String>,

    /// Normalized title without tolerated suffixes, if lenient version
    /// matching also accepts it.
    pub base_title: Option<String>,
}

impl SearchTerms {
    #[must_use]
    pub(crate) fn new(
        track: &LocalTrack,
        metadata: &TrackMetadata,
        version_matching: VersionMatching,
    ) -> Self {
        let base_title = match version_matching {
            VersionMatching::Strict => None,
            VersionMatching::Lenient => metadata.base_title.clone(),
        };
        Self {
            base_title,
            title: track.full_title().trim().to_owned(),
            artist: track
                .artist
                .as_deref()
                .map(str::trim)
                .filter(|artist| !artist.is_empty())
                .map(ToOwned::to_owned),
        }
    }
}

/// The remote service rejects requests, because its rate limit has been exceeded.
///
/// Further requests would also fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RateLimitError {
    /// When the next request is permitted, if known.
    pub retry_after: Option<Duration>,
}

impl fmt::Display for RateLimitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { retry_after } = self;
        f.write_str("rate limit exceeded")?;
        if let Some(retry_after) = retry_after {
            write!(f, ", try again in {retry_after:?}")?;
        }
        Ok(())
    }
}

impl std::error::Error for RateLimitError {}

/// Searches the remote service for local tracks.
pub(crate) trait RemoteSearch {
    /// Name of the remote service for messages.
    const SERVICE: &'static str;

    /// The query for tracks with an ISRC.
    fn isrc_query(&self, isrc: &str) -> String;

    /// Text queries for a track, from the most to the least specific.
    ///
    /// `metadata` is the normalized form of `terms`.
    fn text_queries(&self, terms: &SearchTerms, metadata: &TrackMetadata) -> Vec<String>;

    /// Searches for tracks.
    ///
    /// Fails with a [`RateLimitError`] if further searches would also fail.
    async fn search(&self, query: &str) -> anyhow::Result<Vec<RemoteCandidate>>;

    /// All tracks that the user has liked, which are preferred over other versions.
    async fn liked_tracks(&self) -> anyhow::Result<Vec<RemoteCandidate>>;
}

/// Maximum number of ISRCs of a local track that are searched for.
const MAX_ISRC_SEARCHES: usize = 3;

/// Searches for the candidates of a local track.
///
/// Searches by ISRC first. Only if none of the results shares an ISRC,
/// the results of the first text query with new results are added.
async fn search_candidates<S: RemoteSearch>(
    search: &S,
    terms: &SearchTerms,
    metadata: &TrackMetadata,
) -> anyhow::Result<Vec<RemoteCandidate>> {
    let mut candidates = Vec::<RemoteCandidate>::new();
    for isrc in metadata.isrcs.iter().take(MAX_ISRC_SEARCHES) {
        let found = search.search(&search.isrc_query(isrc)).await?;
        // The ISRCs of the candidates are normalized, i.e. only valid ISRCs match.
        if found
            .iter()
            .any(|candidate| candidate.metadata.shares_isrc(metadata))
        {
            return Ok(found);
        }
        for track in found {
            if candidates.iter().all(|other| other.id != track.id) {
                candidates.push(track);
            }
        }
    }
    for query in search.text_queries(terms, metadata) {
        let mut found = search.search(&query).await?;
        found.retain(|track| candidates.iter().all(|other| other.id != track.id));
        if !found.is_empty() {
            candidates.extend(found);
            break;
        }
    }
    Ok(candidates)
}

/// Parameters for pairing.
pub(crate) struct PairingParams<'a, S> {
    pub pool: &'a SqlitePool,

    /// For reading the ISRC from audio files.
    pub resolver: &'a TrackFileResolver,

    pub thresholds: MatchThresholds,

    /// Searches the remote service for unpaired local tracks, if enabled.
    pub search: Option<&'a S>,
}

/// Pairs the entries of both playlists.
///
/// 1. Existing mappings.
/// 2. Matching within both playlists.
/// 3. Matching remote tracks with the local library.
/// 4. Matching local tracks with the liked tracks of the remote service.
/// 5. Searching the remote service for local tracks.
///
/// Finally, paired remote tracks must be available locally. New
/// automatic matches are added to `mappings`. They replace automatic
/// mappings whose local track no longer exists in the library. Mappings
/// of relocated local tracks are updated before.
///
/// Returns the local library.
pub(crate) async fn pair_entries<K, S>(
    params: &PairingParams<'_, S>,
    mappings: &mut MappingStore,
    entries: &mut Entries<K>,
) -> anyhow::Result<LocalLibrary>
where
    K: SideKey,
    S: RemoteSearch,
{
    let isrcs = &LocalIsrcs::new(params.resolver);
    let library = load_library(params).await?;

    mappings.update_local_tracks(&library);
    for (id, _) in entries.remote.iter().filter_map(RemoteEntry::track) {
        remove_outdated_mapping(mappings, &library, id);
    }
    entries.apply_mappings(mappings);
    // Read all ISRCs concurrently in advance. Almost all of them are needed
    // eventually. Both matching within the playlists and searching rely on
    // the cached ISRCs of open local tracks.
    read_open_isrcs(&entries.local, isrcs).await;
    match_within_playlists(mappings, entries, isrcs, &params.thresholds);
    entries.apply_mappings(mappings);
    match_with_library(mappings, entries, &library, isrcs, &params.thresholds).await;
    entries.apply_mappings(mappings);
    search_local_tracks(params, mappings, entries, &library, isrcs).await;
    entries.apply_mappings(mappings);
    ensure_local_availability(entries, &library);
    // Store the references of new mappings.
    mappings.update_local_tracks(&library);
    Ok(library)
}

/// Removes the mapping of a remote track if it prevents pairing the track
/// again after its local track has been relocated.
fn remove_outdated_mapping(mappings: &mut MappingStore, library: &LocalLibrary, remote: &str) {
    if mappings.remove_outdated_auto(remote, |local| library.contains(local)) {
        log::info!("Removed the mapping of {remote} to a missing local track");
    }
}

/// Updates the local keys of the base after pairing.
///
/// The key of a local track changes when its file is relocated. A pair of
/// the base follows its track, which is identified by the stored reference,
/// even if another track has taken over the old key.
///
/// A pair whose local track cannot be found adopts the new local key of
/// its remote track. Otherwise it is dropped, because its absence does not
/// indicate that the track has been removed from the local playlist. The
/// remote track is then kept as an unpaired track.
///
/// Pairs with an ignored track are also dropped. Otherwise removing one of
/// the tracks would be propagated to the other side.
#[must_use]
pub(crate) fn rekey_base(
    state: &SyncState,
    mappings: &MappingStore,
    library: &LocalLibrary,
) -> Vec<PairKey> {
    let keys_by_ref = library.keys_by_ref();
    let current_key = |local: &str| {
        keys_by_ref.current_key(local, state.local_refs.get(local).map(String::as_str))
    };
    let found_locals = |expected| {
        state
            .base
            .iter()
            .map(|pair| pair.local.as_str())
            .filter(move |local| library.contains(local) && current_key(local) == expected)
    };
    // Pairs with an up to date key take precedence, followed by relocated tracks.
    // The key of a deleted track might belong to one of them by now.
    let mut unchanged = found_locals(CurrentKey::Unchanged).collect::<HashSet<_>>();
    let mut used_locals = unchanged.clone();
    let relocated = state
        .base
        .iter()
        .map(|pair| match current_key(&pair.local) {
            CurrentKey::Changed(key) => Some(key).filter(|key| used_locals.insert(key)),
            CurrentKey::Unchanged | CurrentKey::Orphaned => None,
        })
        .collect::<Vec<_>>();
    unchanged.extend(found_locals(CurrentKey::Orphaned).filter(|local| used_locals.insert(local)));
    state
        .base
        .iter()
        .zip(relocated)
        .filter_map(|(pair, relocated)| {
            if let Some(key) = relocated {
                log::info!(
                    "Local track \"{old}\" has been relocated to \"{key}\"",
                    old = pair.local
                );
                return Some(PairKey {
                    local: key.to_owned(),
                    remote: pair.remote.clone(),
                });
            }
            if unchanged.contains(pair.local.as_str()) {
                return Some(pair.clone());
            }
            let rekeyed = mappings
                .find_by_remote(&pair.remote)
                .and_then(Mapping::pair)
                .filter(|pair| {
                    library.contains(&pair.local) && !used_locals.contains(pair.local.as_str())
                });
            log::info!(
                "Local track \"{old}\" is missing in the library, {new}",
                old = pair.local,
                new = rekeyed.as_ref().map_or_else(
                    || "ignoring its previous synchronization".to_owned(),
                    |pair| format!("replaced by \"{}\"", pair.local)
                )
            );
            rekeyed
        })
        .filter(|pair| !mappings.is_pair_ignored(pair))
        .collect()
}

/// Matches unpaired tracks within both playlists.
///
/// The ISRCs of all open local tracks must have been read before.
fn match_within_playlists<K: SideKey>(
    mappings: &mut MappingStore,
    entries: &Entries<K>,
    isrcs: &LocalIsrcs<'_>,
    thresholds: &MatchThresholds,
) {
    let candidates = entries
        .remote
        .iter()
        .filter(|entry| entry.status.is_open())
        .filter_map(RemoteEntry::track)
        .filter(|(id, _)| mappings.find_by_remote(id).is_none())
        .collect::<Vec<_>>();
    let local_tracks = entries
        .local
        .iter()
        .filter(|entry| entry.status.is_open())
        .filter_map(|entry| {
            // A shared ISRC matches regardless of the title and artists.
            let metadata = entry
                .metadata(isrcs)
                .filter(|metadata| metadata.is_matchable())?;
            Some((entry.key.as_str(), metadata))
        });
    pair_best_matches(
        mappings,
        local_tracks,
        &candidates,
        thresholds.min_relevant_score(),
        thresholds.version_matching,
        |scored| match select_best_scored(scored.to_vec(), thresholds) {
            MatchOutcome::Matched { index, score } => Some((index, score)),
            MatchOutcome::Ambiguous { .. } | MatchOutcome::Unmatched => None,
        },
    );
}

/// Matches local tracks with the liked tracks of the remote service.
///
/// Only accepts matches that no other version could surpass by more than the
/// margin, i.e. searching for other versions is not needed.
fn match_with_liked_tracks<'a>(
    mappings: &mut MappingStore,
    local_tracks: impl IntoIterator<Item = (&'a str, &'a TrackMetadata)>,
    liked_tracks: &[RemoteCandidate],
    thresholds: &MatchThresholds,
) {
    const MAX_SCORE: f64 = 1.0;
    let candidates = liked_tracks
        .iter()
        .filter(|track| mappings.find_by_remote(&track.id).is_none())
        .map(|track| (track.id.as_str(), &track.metadata))
        .collect::<Vec<_>>();
    pair_best_matches(
        mappings,
        local_tracks,
        &candidates,
        thresholds.accept.max(MAX_SCORE - thresholds.margin),
        thresholds.version_matching,
        |scored| select_best_preferred(scored, MAX_SCORE, thresholds, |_| true),
    );
}

/// Pairs local tracks with remote candidates.
///
/// The best matches are paired first, regardless of the order of the tracks.
/// Otherwise a track could be paired with a similar track although another
/// track matches exactly. The remaining tracks are then matched again with
/// the remaining candidates.
///
/// `select` chooses among the candidates that reach the minimum score.
fn pair_best_matches<'a>(
    mappings: &mut MappingStore,
    local_tracks: impl IntoIterator<Item = (&'a str, &'a TrackMetadata)>,
    candidates: &[(&str, &TrackMetadata)],
    min_score: f64,
    version_matching: VersionMatching,
    select: impl Fn(&[(usize, MatchScore)]) -> Option<(usize, MatchScore)>,
) {
    // Comparing all tracks is expensive and only needed once.
    let mut unpaired = local_tracks
        .into_iter()
        .filter_map(|(key, metadata)| {
            let scored = score_candidates(
                metadata,
                candidates.iter().map(|(_, metadata)| *metadata),
                min_score,
                version_matching,
            );
            (!scored.is_empty()).then_some((key, scored))
        })
        .collect::<Vec<_>>();
    loop {
        let mut matches = unpaired
            .iter()
            .enumerate()
            .filter_map(|(local, (_, scored))| {
                select(scored).map(|(index, score)| (local, index, score))
            })
            .collect::<Vec<_>>();
        // Stable sort preserves the order of equal matches.
        matches.sort_by(|(_, _, lhs), (_, _, rhs)| lhs.cmp_best_first(rhs));
        let mut paired_locals = HashSet::new();
        let mut paired_candidates = HashSet::new();
        for (local, candidate, score) in matches {
            if !paired_candidates.contains(&candidate)
                && mappings.insert_auto(unpaired[local].0, candidates[candidate].0, score.score)
            {
                paired_locals.insert(local);
                paired_candidates.insert(candidate);
            }
        }
        if paired_locals.is_empty() {
            return;
        }
        unpaired = without_indexes(unpaired, &paired_locals);
        for (_, scored) in &mut unpaired {
            scored.retain(|(candidate, _)| !paired_candidates.contains(candidate));
        }
    }
}

fn without_indexes<T>(items: Vec<T>, indexes: &HashSet<usize>) -> Vec<T> {
    items
        .into_iter()
        .enumerate()
        .filter(|(index, _)| !indexes.contains(index))
        .map(|(_, item)| item)
        .collect()
}

/// Matches unpaired remote tracks with the local library.
///
/// The best matches are paired first.
async fn match_with_library<K: SideKey>(
    mappings: &mut MappingStore,
    entries: &mut Entries<K>,
    library: &LocalLibrary,
    isrcs: &LocalIsrcs<'_>,
    thresholds: &MatchThresholds,
) {
    let open_tracks = entries
        .remote
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.status.is_open())
        .filter_map(|(position, entry)| Some((position, entry.track()?)));
    let mut outcomes = stream::iter(open_tracks)
        .map(|(position, (id, metadata))| async move {
            let outcome = library.find(metadata, thresholds, isrcs).await;
            (position, id.to_owned(), outcome)
        })
        .buffered(MAX_CONCURRENT_LIBRARY_MATCHES)
        .collect::<Vec<_>>()
        .await;
    outcomes.sort_by(|(_, _, lhs), (_, _, rhs)| lhs.cmp_best_first(rhs));
    for (position, id, outcome) in outcomes {
        let entry = &mut entries.remote[position];
        let report_candidate = |index: usize, score: f64| {
            let track = &library.tracks()[index];
            ReportCandidate {
                track: track.report_track(None, isrcs.cached(track).as_deref()),
                score,
            }
        };
        if let Some((reason, candidates)) = resolve_outcome(
            outcome,
            |index, score| mappings.insert_auto(&library.tracks()[index].key, &id, score),
            report_candidate,
        ) {
            let unpaired =
                UnpairedTrack::new(entry.report.clone(), reason).with_candidates(candidates);
            entry.status = Status::Unpaired(if reason == UnpairedReason::NotFound {
                unpaired.with_message("not found in the local library")
            } else {
                unpaired
            });
        }
    }
}

/// Reads and caches the ISRCs of all open local tracks concurrently.
async fn read_open_isrcs(entries: &[LocalEntry], isrcs: &LocalIsrcs<'_>) {
    let open_tracks = entries
        .iter()
        .filter(|entry| entry.status.is_open())
        .filter_map(LocalEntry::track);
    stream::iter(open_tracks)
        .for_each_concurrent(MAX_CONCURRENT_ISRC_READS, |track| async move {
            isrcs.get(track).await;
        })
        .await;
}

/// An unpaired local track that is searched for.
struct SearchedTrack {
    position: usize,
    report: ReportTrack,
    terms: SearchTerms,
    metadata: TrackMetadata,
}

type SearchResult = anyhow::Result<Vec<RemoteCandidate>>;

/// Matches the searched tracks with their candidates, best matches first.
///
/// Among similar candidates those with a preferred id are selected.
fn match_search_results(
    searched: Vec<SearchedTrack>,
    results: Vec<SearchResult>,
    thresholds: &MatchThresholds,
    is_preferred: impl Fn(&str) -> bool,
) -> Vec<(SearchedTrack, SearchResult, MatchOutcome)> {
    let select = |metadata: &TrackMetadata, candidates: &[RemoteCandidate]| {
        let scored = score_candidates(
            metadata,
            candidates.iter().map(|candidate| &candidate.metadata),
            thresholds.min_relevant_score(),
            thresholds.version_matching,
        );
        let best_score = scored
            .iter()
            .map(|(_, score)| score.score)
            .fold(0.0, f64::max);
        select_best_preferred(&scored, best_score, thresholds, |index| {
            is_preferred(&candidates[index].id)
        })
        .map_or_else(
            || select_best_scored(scored, thresholds),
            |(index, score)| MatchOutcome::Matched { index, score },
        )
    };
    let mut results = searched
        .into_iter()
        .zip(results)
        .map(|(track, result)| {
            let outcome = result
                .as_ref()
                .map_or(MatchOutcome::Unmatched, |candidates| {
                    select(&track.metadata, candidates)
                });
            (track, result, outcome)
        })
        .collect::<Vec<_>>();
    // Stable sort preserves the order of equal matches.
    results.sort_by(|(_, _, lhs), (_, _, rhs)| lhs.cmp_best_first(rhs));
    results
}

/// Collects the open local tracks that could be searched for.
///
/// All other open entries are marked as unpaired.
fn collect_searchable(
    entries: &mut [LocalEntry],
    isrcs: &LocalIsrcs<'_>,
    version_matching: VersionMatching,
) -> Vec<SearchedTrack> {
    let mut searchable = Vec::new();
    for (position, entry) in entries.iter_mut().enumerate() {
        if !entry.status.is_open() {
            continue;
        }
        let (Some(track), Some(metadata)) = (entry.track(), entry.metadata(isrcs)) else {
            let report = ReportTrack {
                key: entry.key.clone(),
                position: Some(position),
                ..Default::default()
            };
            entry.status = Status::Unpaired(UnpairedTrack::new(report, UnpairedReason::Missing));
            continue;
        };
        let report = track.report_track(Some(position), isrcs.cached(track).as_deref());
        if metadata.is_matchable() {
            searchable.push(SearchedTrack {
                position,
                report,
                terms: SearchTerms::new(track, metadata, version_matching),
                metadata: metadata.clone(),
            });
        } else {
            entry.status = Status::Unpaired(UnpairedTrack::new(
                report,
                UnpairedReason::InsufficientMetadata,
            ));
        }
    }
    searchable
}

/// Marks the entries of all searched tracks as unpaired for the same reason.
fn mark_unpaired(
    entries: &mut [LocalEntry],
    searched: Vec<SearchedTrack>,
    reason: UnpairedReason,
    message: &str,
) {
    for SearchedTrack {
        position,
        report,
        terms: _,
        metadata: _,
    } in searched
    {
        entries[position].status =
            Status::Unpaired(UnpairedTrack::new(report, reason).with_message(message));
    }
}

/// Searches for the candidates of multiple tracks concurrently.
///
/// The remaining searches are skipped after the rate limit has been exceeded.
async fn run_searches<S: RemoteSearch>(
    search: &S,
    searched: &[SearchedTrack],
) -> Vec<SearchResult> {
    let rate_limit_error = &Cell::new(None::<RateLimitError>);
    stream::iter(searched)
        .map(|track| async move {
            if let Some(err) = rate_limit_error.get() {
                return Err(err).context("search skipped");
            }
            let result = search_candidates(search, &track.terms, &track.metadata).await;
            if let Err(err) = &result
                && let Some(err) = err.downcast_ref::<RateLimitError>()
            {
                rate_limit_error.set(Some(*err));
            }
            result
        })
        .buffered(MAX_CONCURRENT_SEARCHES)
        .collect()
        .await
}

/// Searches the remote service for unpaired local tracks.
///
/// Versions that the user has liked are preferred. The best matches are
/// paired first.
///
/// The ISRCs of all open local tracks must have been read before.
async fn search_local_tracks<K, S>(
    params: &PairingParams<'_, S>,
    mappings: &mut MappingStore,
    entries: &mut Entries<K>,
    library: &LocalLibrary,
    isrcs: &LocalIsrcs<'_>,
) where
    S: RemoteSearch,
{
    let PairingParams {
        thresholds, search, ..
    } = *params;
    let remote_name = S::SERVICE;
    let mut searched = collect_searchable(&mut entries.local, isrcs, thresholds.version_matching);
    let Some(search) = search else {
        let message = format!("not found in the {remote_name} playlist, searching is disabled");
        mark_unpaired(
            &mut entries.local,
            searched,
            UnpairedReason::NotFound,
            &message,
        );
        return;
    };
    if searched.is_empty() {
        return;
    }
    log::info!("Loading liked {remote_name} tracks...");
    let liked_tracks = match search.liked_tracks().await {
        Ok(liked_tracks) => liked_tracks,
        Err(err) => {
            // Mappings are permanent, i.e. don't choose other versions instead.
            log::warn!("Failed to load liked {remote_name} tracks: {err:#}");
            mark_unpaired(
                &mut entries.local,
                searched,
                UnpairedReason::Failed,
                &format!("{err:#}"),
            );
            return;
        }
    };
    match_with_liked_tracks(
        mappings,
        searched
            .iter()
            .map(|track| (entries.local[track.position].key.as_str(), &track.metadata)),
        &liked_tracks,
        &thresholds,
    );
    // Matched tracks remain open until their new mapping is applied.
    searched.retain(|track| {
        mappings
            .find_by_local(&entries.local[track.position].key)
            .is_none()
    });
    if searched.is_empty() {
        return;
    }
    let liked_ids = liked_tracks
        .iter()
        .map(|track| track.id.as_str())
        .collect::<HashSet<_>>();
    log::info!(
        "Searching {remote_name} for {count} local track(s)...",
        count = searched.len()
    );
    let results = run_searches(search, &searched).await;
    let results = match_search_results(searched, results, &thresholds, |id| {
        liked_ids.contains(id) && mappings.find_by_remote(id).is_none()
    });
    for (track, result, outcome) in results {
        let SearchedTrack {
            position, report, ..
        } = track;
        let entry = &mut entries.local[position];
        let unpaired = match result {
            Ok(candidates) => {
                let Some((reason, report_candidates)) = resolve_outcome(
                    outcome,
                    |index, score| {
                        let id = &candidates[index].id;
                        remove_outdated_mapping(mappings, library, id);
                        mappings.insert_auto(&entry.key, id, score)
                    },
                    |index, score| ReportCandidate {
                        track: candidates[index].report.clone(),
                        score,
                    },
                ) else {
                    // Remains open until the new mapping is applied.
                    continue;
                };
                UnpairedTrack::new(report, reason).with_candidates(report_candidates)
            }
            Err(err) => {
                log::warn!(
                    "Failed to search for local track \"{key}\": {err:#}",
                    key = entry.key
                );
                UnpairedTrack::new(report, UnpairedReason::Failed).with_message(format!("{err:#}"))
            }
        };
        entry.status = Status::Unpaired(unpaired);
    }
}

/// Unpairs remote tracks whose mapped local track is missing in the library.
fn ensure_local_availability<K>(entries: &mut Entries<K>, library: &LocalLibrary) {
    let playlist_keys = entries
        .local
        .iter()
        .map(|entry| entry.key.as_str())
        .collect::<HashSet<_>>();
    for entry in &mut entries.remote {
        if let Some(PairKey { local, .. }) = entry.status.pair()
            && !playlist_keys.contains(local.as_str())
            && !library.contains(local)
        {
            let message = format!("the mapped local track \"{local}\" is missing in the library");
            entry.status = Status::Unpaired(
                UnpairedTrack::new(entry.report.clone(), UnpairedReason::NotFound)
                    .with_message(message),
            );
        }
    }
}

/// Loads the local library.
async fn load_library<S: RemoteSearch>(
    params: &PairingParams<'_, S>,
) -> anyhow::Result<LocalLibrary> {
    log::info!(
        "Loading local library for matching {remote_name} tracks...",
        remote_name = S::SERVICE
    );
    let tracks = load_local_tracks(params.pool)
        .await
        .context("load local library")?;
    Ok(LocalLibrary::new(tracks))
}

/// Resolves the outcome of matching a track.
///
/// `insert` adds the mapping for a match and returns `false` if the
/// candidate is already paired. Returns `None` if the mapping has been
/// added, otherwise the reason and the candidates.
fn resolve_outcome(
    outcome: MatchOutcome,
    insert: impl FnOnce(usize, f64) -> bool,
    report_candidate: impl Fn(usize, f64) -> ReportCandidate,
) -> Option<(UnpairedReason, Vec<ReportCandidate>)> {
    match outcome {
        MatchOutcome::Matched { index, score } => {
            if insert(index, score.score) {
                return None;
            }
            Some((
                UnpairedReason::CandidateAlreadyPaired,
                vec![report_candidate(index, score.score)],
            ))
        }
        MatchOutcome::Ambiguous { candidates } => Some((
            UnpairedReason::Ambiguous,
            candidates
                .into_iter()
                .map(|(index, score)| report_candidate(index, score.score))
                .collect(),
        )),
        MatchOutcome::Unmatched => Some((UnpairedReason::NotFound, Vec::new())),
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, future};

    use crate::{
        DbUuid, TrackId,
        audio_file_comment::tests::flac_file,
        playlist_sync::{InitialSync, Side, plan_sync, target_keys},
        test_db::empty_database,
        test_dir::TestDir,
        test_path::{library_path, root_path},
    };

    use super::*;

    /// Finds the same tracks for any query.
    #[derive(Default)]
    struct FakeSearch {
        found: Vec<(&'static str, TrackMetadata)>,
        liked: Vec<(&'static str, TrackMetadata)>,
        count: Cell<usize>,
    }

    impl FakeSearch {
        fn new(found: Vec<(&'static str, TrackMetadata)>) -> Self {
            Self {
                found,
                ..Default::default()
            }
        }
    }

    fn remote_candidates(tracks: &[(&str, TrackMetadata)]) -> Vec<RemoteCandidate> {
        tracks
            .iter()
            .map(|(id, metadata)| RemoteCandidate {
                id: (*id).to_owned(),
                metadata: metadata.clone(),
                report: ReportTrack::default(),
            })
            .collect()
    }

    impl RemoteSearch for FakeSearch {
        const SERVICE: &'static str = "Fake";

        fn isrc_query(&self, isrc: &str) -> String {
            isrc.to_owned()
        }

        fn text_queries(&self, terms: &SearchTerms, _metadata: &TrackMetadata) -> Vec<String> {
            vec![terms.title.clone()]
        }

        async fn search(&self, _query: &str) -> anyhow::Result<Vec<RemoteCandidate>> {
            self.count.update(|count| count + 1);
            future::ready(Ok(remote_candidates(&self.found))).await
        }

        async fn liked_tracks(&self) -> anyhow::Result<Vec<RemoteCandidate>> {
            future::ready(Ok(remote_candidates(&self.liked))).await
        }
    }

    fn metadata(title: &str) -> TrackMetadata {
        TrackMetadata::new(title, ["Artist"], Some(200.0), None)
    }

    fn local_track(id: i64, path: &str, title: &str) -> LocalTrack {
        LocalTrack {
            key: path.to_owned(),
            track_ref: OriginTrackRef {
                id: TrackId::new(id),
                db_uuid: DbUuid::nil(),
            },
            path: Some(path.to_owned()),
            title: Some(title.to_owned()),
            artist: Some("Artist".to_owned()),
            album: None,
            remixer: None,
            length: Some(200),
        }
    }

    fn entries(local: &[LocalTrack], remote: &[(&str, &str)]) -> Entries<String> {
        Entries {
            local: local
                .iter()
                .cloned()
                .map(|track| LocalEntry::new(LocalPlaylistItem::Track(track)))
                .collect(),
            remote: remote
                .iter()
                .map(|(id, title)| RemoteEntry {
                    key: (*id).to_owned(),
                    metadata: Some(metadata(title)),
                    report: ReportTrack::default(),
                    status: Status::Pending,
                })
                .collect(),
        }
    }

    async fn pair(
        library: &[LocalTrack],
        search: Option<&FakeSearch>,
        mappings: &mut MappingStore,
        entries: &mut Entries<String>,
    ) -> LocalLibrary {
        let pool = empty_database().await;
        for track in library {
            sqlx::query(
                r#"INSERT INTO "Track" ("originDatabaseUuid","originTrackId","path","title","artist","length") VALUES (?1,?2,?3,?4,?5,?6)"#,
            )
            .bind(track.track_ref.db_uuid)
            .bind(track.track_ref.id)
            .bind(&track.path)
            .bind(&track.title)
            .bind(&track.artist)
            .bind(track.length.map(|length| i64::try_from(length).unwrap()))
            .execute(&pool)
            .await
            .unwrap();
        }
        let params = PairingParams {
            pool: &pool,
            resolver: &TrackFileResolver::new(library_path(root_path())),
            thresholds: MatchThresholds::default(),
            search,
        };
        pair_entries(&params, mappings, entries).await.unwrap()
    }

    fn pair_key(local: &str, remote: &str) -> PairKey {
        PairKey {
            local: local.to_owned(),
            remote: remote.to_owned(),
        }
    }

    fn sync_state(base: Vec<PairKey>) -> SyncState {
        SyncState::new(
            "database".to_owned(),
            "local".to_owned(),
            "remote".to_owned(),
            None,
            base,
        )
    }

    #[test]
    fn base_follows_relocated_tracks() {
        let before = LocalLibrary::new(vec![
            local_track(1, "../a.mp3", "a"),
            local_track(2, "../b.mp3", "b"),
        ]);
        let state = sync_state(vec![pair_key("../a.mp3", "ra"), pair_key("../b.mp3", "rb")])
            .with_local_refs(&before);
        // Another track has taken over the path of the first track.
        let after = LocalLibrary::new(vec![
            local_track(1, "../new/a.mp3", "a"),
            local_track(2, "../b.mp3", "b"),
            local_track(3, "../a.mp3", "c"),
        ]);
        assert_eq!(
            rekey_base(&state, &MappingStore::default(), &after),
            [pair_key("../new/a.mp3", "ra"), pair_key("../b.mp3", "rb")]
        );
        // The second track has taken over the path of the deleted first track.
        let after = LocalLibrary::new(vec![local_track(2, "../a.mp3", "b")]);
        assert_eq!(
            rekey_base(&state, &MappingStore::default(), &after),
            [pair_key("../a.mp3", "rb")]
        );
        // Tracks that have been imported again are still found by their path.
        let after = LocalLibrary::new(vec![
            local_track(3, "../a.mp3", "a"),
            local_track(4, "../b.mp3", "b"),
        ]);
        assert_eq!(
            rekey_base(&state, &MappingStore::default(), &after),
            state.base
        );
    }

    /// Synchronizes with a base of a single pair and returns the new keys of both sides.
    async fn sync_with_base(
        library: &[LocalTrack],
        search: Option<&FakeSearch>,
        mappings: &mut MappingStore,
        mut entries: Entries<String>,
    ) -> (Vec<String>, Vec<String>) {
        let state = sync_state(vec![pair_key("../old/a.mp3", "ra")]);
        let library = pair(library, search, mappings, &mut entries).await;
        let plan = plan_sync(
            Some(&rekey_base(&state, mappings, &library)),
            entries.local_items(),
            entries.remote_items(),
            InitialSync::default(),
            Side::Local,
        );
        (
            target_keys(&plan.local_target, Side::Local),
            target_keys(&plan.remote_target, Side::Remote),
        )
    }

    #[tokio::test]
    async fn best_matches_are_paired_first() {
        // The first track is similar, but the second track matches exactly.
        let tracks = [
            local_track(1, "../a.mp3", "Wonderful Songs"),
            local_track(2, "../b.mp3", "Wonderful Song"),
        ];
        let search = FakeSearch::new(vec![("r", metadata("Wonderful Song"))]);
        for (remote, search) in [
            // Within both playlists.
            (&[("r", "Wonderful Song")][..], None),
            // By searching.
            (&[], Some(&search)),
        ] {
            let mut mappings = MappingStore::default();
            let mut entries = entries(&tracks, remote);
            pair(&tracks, search, &mut mappings, &mut entries).await;
            assert_eq!(
                mappings.find_by_remote("r").and_then(Mapping::pair),
                Some(pair_key("../b.mp3", "r"))
            );
            assert!(matches!(entries.local[0].status, Status::Unpaired(_)));
        }

        // Within the library.
        let mut mappings = MappingStore::default();
        let mut entries = entries(&[], &[("r1", "Wonderful Songs"), ("r2", "Wonderful Song")]);
        pair(&tracks[1..], None, &mut mappings, &mut entries).await;
        assert_eq!(
            mappings.find_by_local("../b.mp3").and_then(Mapping::pair),
            Some(pair_key("../b.mp3", "r2"))
        );
        assert!(matches!(entries.remote[0].status, Status::Unpaired(_)));
    }

    #[tokio::test]
    async fn shared_isrc_matches_regardless_of_metadata() {
        let dir = TestDir::new("pairing-isrc");
        fs::write(dir.join("a.flac"), flac_file(&["ISRC=USRC17607839"])).unwrap();
        for title in ["Transliterated", ""] {
            let mut entries = entries(&[local_track(1, "../a.flac", title)], &[("r", "Song")]);
            entries.remote[0].metadata = Some(metadata("Song").with_isrc(Some("USRC17607839")));
            let resolver = TrackFileResolver::new(library_path(&dir));
            let isrcs = LocalIsrcs::new(&resolver);
            read_open_isrcs(&entries.local, &isrcs).await;
            let mut mappings = MappingStore::default();
            match_within_playlists(&mut mappings, &entries, &isrcs, &MatchThresholds::default());
            assert_eq!(
                mappings.find_by_remote("r").and_then(Mapping::pair),
                Some(pair_key("../a.flac", "r")),
                "{title}"
            );
        }
    }

    /// Always exceeds the rate limit.
    #[derive(Default)]
    struct RateLimitedSearch {
        count: Cell<usize>,
    }

    impl RemoteSearch for RateLimitedSearch {
        const SERVICE: &'static str = "RateLimited";

        fn isrc_query(&self, isrc: &str) -> String {
            isrc.to_owned()
        }

        fn text_queries(&self, terms: &SearchTerms, _metadata: &TrackMetadata) -> Vec<String> {
            vec![terms.title.clone()]
        }

        async fn search(&self, _query: &str) -> anyhow::Result<Vec<RemoteCandidate>> {
            self.count.update(|count| count + 1);
            tokio::task::yield_now().await;
            Err(RateLimitError { retry_after: None }).context("search")
        }

        async fn liked_tracks(&self) -> anyhow::Result<Vec<RemoteCandidate>> {
            future::ready(Ok(Vec::new())).await
        }
    }

    /// Fails to load the liked tracks.
    struct FailingLikedTracks;

    impl RemoteSearch for FailingLikedTracks {
        const SERVICE: &'static str = "Failing";

        fn isrc_query(&self, isrc: &str) -> String {
            isrc.to_owned()
        }

        fn text_queries(&self, terms: &SearchTerms, _metadata: &TrackMetadata) -> Vec<String> {
            vec![terms.title.clone()]
        }

        async fn search(&self, _query: &str) -> anyhow::Result<Vec<RemoteCandidate>> {
            future::ready(Ok(remote_candidates(&[("other", metadata("Song"))]))).await
        }

        async fn liked_tracks(&self) -> anyhow::Result<Vec<RemoteCandidate>> {
            future::ready(Err(anyhow::anyhow!("liked"))).await
        }
    }

    #[tokio::test]
    async fn no_other_version_is_chosen_if_liked_tracks_are_unknown() {
        let mut mappings = MappingStore::default();
        let mut entries = entries(&[local_track(1, "../a.mp3", "Song")], &[]);
        let pool = empty_database().await;
        let params = PairingParams {
            pool: &pool,
            resolver: &TrackFileResolver::new(library_path(root_path())),
            thresholds: MatchThresholds::default(),
            search: Some(&FailingLikedTracks),
        };
        pair_entries(&params, &mut mappings, &mut entries)
            .await
            .unwrap();
        assert_eq!(mappings.mappings(), []);
        assert!(matches!(
            &entries.local[0].status,
            Status::Unpaired(unpaired) if unpaired.reason == UnpairedReason::Failed
        ));
    }

    /// Pairs local tracks by searching and returns the pairs and the number of searches.
    async fn pair_by_search(tracks: &[LocalTrack], search: FakeSearch) -> (Vec<PairKey>, usize) {
        let mut mappings = MappingStore::default();
        let mut entries = entries(tracks, &[]);
        pair(tracks, Some(&search), &mut mappings, &mut entries).await;
        let pairs = entries
            .local
            .iter()
            .filter_map(|entry| entry.status.pair().cloned())
            .collect();
        (pairs, search.count.get())
    }

    #[tokio::test]
    async fn liked_versions_are_preferred() {
        let tracks = [local_track(1, "../a.mp3", "Song")];
        // The duration of the other version is closer.
        let mut liked_version = metadata("Song");
        liked_version.duration_secs = Some(210.0);
        let search = FakeSearch {
            found: vec![("other", metadata("Song"))],
            liked: vec![("liked", liked_version)],
            ..Default::default()
        };
        assert_eq!(
            pair_by_search(&tracks, search).await,
            (vec![pair_key("../a.mp3", "liked")], 0)
        );
    }

    #[tokio::test]
    async fn liked_versions_are_preferred_among_similar_search_results() {
        // Neither version matches exactly, i.e. searching is needed.
        let tracks = [local_track(1, "../a.mp3", "Wonderful Song Tonight")];
        let version = metadata("Wonderful Songs Tonite");
        let thresholds = MatchThresholds::default();
        let wanted = metadata("Wonderful Song Tonight");
        let scored = score_candidates(&wanted, [&version], 0.0, thresholds.version_matching);
        let score = scored[0].1.score;
        assert!(
            score >= thresholds.accept && score < 1.0 - thresholds.margin,
            "{score}"
        );
        let search = FakeSearch {
            found: vec![("other", version.clone()), ("liked", version.clone())],
            liked: vec![("liked", version)],
            ..Default::default()
        };
        assert_eq!(
            pair_by_search(&tracks, search).await,
            (vec![pair_key("../a.mp3", "liked")], 1)
        );
    }

    #[tokio::test]
    async fn different_liked_tracks_are_not_preferred() {
        let tracks = [local_track(1, "../a.mp3", "Song")];
        let mut other_edit = metadata("Song");
        other_edit.duration_secs = Some(300.0);
        let search = FakeSearch {
            found: vec![("other", metadata("Song"))],
            liked: vec![("live", metadata("Song (Live)")), ("edit", other_edit)],
            ..Default::default()
        };
        assert_eq!(
            pair_by_search(&tracks, search).await,
            (vec![pair_key("../a.mp3", "other")], 1)
        );
    }

    #[tokio::test]
    async fn liked_version_is_only_paired_once() {
        let tracks = [
            local_track(1, "../a.mp3", "Song"),
            local_track(2, "../b.mp3", "Song"),
        ];
        let search = FakeSearch {
            found: vec![("other", metadata("Song"))],
            liked: vec![("liked", metadata("Song"))],
            ..Default::default()
        };
        assert_eq!(
            pair_by_search(&tracks, search).await,
            (
                vec![pair_key("../a.mp3", "liked"), pair_key("../b.mp3", "other")],
                1
            )
        );
    }

    #[tokio::test]
    async fn searching_stops_after_exceeding_the_rate_limit() {
        let tracks = (0..20)
            .map(|id| local_track(id, &format!("../{id}.mp3"), "Song"))
            .collect::<Vec<_>>();
        let mut entries = entries(&tracks, &[]);
        let search = RateLimitedSearch::default();
        let pool = empty_database().await;
        let params = PairingParams {
            pool: &pool,
            resolver: &TrackFileResolver::new(library_path(root_path())),
            thresholds: MatchThresholds::default(),
            search: Some(&search),
        };
        pair_entries(&params, &mut MappingStore::default(), &mut entries)
            .await
            .unwrap();
        assert_eq!(search.count.get(), MAX_CONCURRENT_SEARCHES);
        assert!(entries.local.iter().all(|entry| matches!(
            &entry.status,
            Status::Unpaired(unpaired) if unpaired.reason == UnpairedReason::Failed
        )));
    }

    #[tokio::test]
    async fn remaining_tracks_are_matched_again() {
        // Both tracks prefer the same counterpart.
        let tracks = [
            local_track(1, "../a.mp3", "Wonderful Songs"),
            local_track(2, "../b.mp3", "Wonderful Song"),
        ];
        let mut mappings = MappingStore::default();
        let mut entries = entries(
            &tracks,
            &[("r1", "Wonderful Song"), ("r2", "Wonderfully Songs")],
        );
        pair(&tracks, None, &mut mappings, &mut entries).await;
        assert_eq!(mappings.mappings().len(), 2);
        assert_eq!(
            mappings.find_by_remote("r1").and_then(Mapping::pair),
            Some(pair_key("../b.mp3", "r1"))
        );
    }

    fn auto_mapping() -> MappingStore {
        let mut mappings = MappingStore::default();
        assert!(mappings.insert_auto("../old/a.mp3", "ra", 1.0));
        mappings
    }

    #[tokio::test]
    async fn relocated_track_is_paired_again() {
        let track = local_track(1, "../new/a.mp3", "Song");
        let mut mappings = auto_mapping();
        let (local, remote) = sync_with_base(
            std::slice::from_ref(&track),
            None,
            &mut mappings,
            entries(std::slice::from_ref(&track), &[("ra", "Song")]),
        )
        .await;
        assert_eq!(local, ["../new/a.mp3"]);
        assert_eq!(remote, ["ra"]);
        assert_eq!(
            mappings.find_by_remote("ra").and_then(Mapping::pair),
            Some(pair_key("../new/a.mp3", "ra"))
        );
    }

    #[tokio::test]
    async fn relocated_track_is_still_ignored() {
        let mut mappings = MappingStore::default();
        mappings.ignore_local("../old/a.mp3");
        for path in ["../old/a.mp3", "../new/a.mp3"] {
            let track = local_track(1, path, "Song");
            let mut entries = entries(std::slice::from_ref(&track), &[]);
            pair(
                std::slice::from_ref(&track),
                Some(&FakeSearch::new(vec![("ra", metadata("Song"))])),
                &mut mappings,
                &mut entries,
            )
            .await;
            assert!(matches!(entries.local[0].status, Status::Ignored), "{path}");
            assert!(mappings.find_by_remote("ra").is_none());
        }
        assert!(mappings.find_by_local("../new/a.mp3").is_some());
    }

    #[tokio::test]
    async fn ignored_track_is_kept_after_removing_its_counterpart() {
        let track = local_track(1, "../old/a.mp3", "Song");
        let tracks = std::slice::from_ref(&track);
        let mut local_ignored = auto_mapping();
        local_ignored.ignore_local("../old/a.mp3");
        let mut remote_ignored = auto_mapping();
        remote_ignored.ignore_remote("ra");
        for (mut mappings, is_remote_removed) in [(local_ignored, true), (remote_ignored, false)] {
            // Both tracks are still present.
            let (local, remote) = sync_with_base(
                tracks,
                None,
                &mut mappings,
                entries(tracks, &[("ra", "Song")]),
            )
            .await;
            assert_eq!(local, ["../old/a.mp3"]);
            assert_eq!(remote, ["ra"]);

            if is_remote_removed {
                let (local, remote) =
                    sync_with_base(tracks, None, &mut mappings, entries(tracks, &[])).await;
                assert_eq!(local, ["../old/a.mp3"]);
                assert!(remote.is_empty(), "{remote:?}");
            } else {
                let (local, remote) =
                    sync_with_base(tracks, None, &mut mappings, entries(&[], &[("ra", "Song")]))
                        .await;
                assert!(local.is_empty(), "{local:?}");
                assert_eq!(remote, ["ra"]);
            }
        }
    }

    #[tokio::test]
    async fn removal_of_relocated_track_is_synchronized() {
        let track = local_track(1, "../new/a.mp3", "Song");
        // Removed from the local playlist.
        let (local, remote) = sync_with_base(
            std::slice::from_ref(&track),
            None,
            &mut auto_mapping(),
            entries(&[], &[("ra", "Song")]),
        )
        .await;
        assert!(local.is_empty(), "{local:?}");
        assert!(remote.is_empty(), "{remote:?}");
        // Removed from the remote playlist.
        let (local, remote) = sync_with_base(
            std::slice::from_ref(&track),
            Some(&FakeSearch::new(vec![("ra", metadata("Song"))])),
            &mut auto_mapping(),
            entries(std::slice::from_ref(&track), &[]),
        )
        .await;
        assert!(local.is_empty(), "{local:?}");
        assert!(remote.is_empty(), "{remote:?}");
    }

    #[tokio::test]
    async fn remote_track_is_kept_if_its_local_track_is_missing() {
        // Neither the automatic nor the manual mapping can be restored.
        let mut manual_mapping = MappingStore::default();
        manual_mapping.set_manual("../old/a.mp3", "ra");
        for mut mappings in [auto_mapping(), manual_mapping] {
            let track = local_track(1, "../new/a.mp3", "Renamed");
            let (local, remote) = sync_with_base(
                std::slice::from_ref(&track),
                None,
                &mut mappings,
                entries(std::slice::from_ref(&track), &[("ra", "Song")]),
            )
            .await;
            assert_eq!(local, ["../new/a.mp3"]);
            assert_eq!(remote, ["ra"]);
        }
    }
}
