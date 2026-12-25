// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! Pairing of the tracks of a local and a remote playlist.

use std::{
    cell::OnceCell,
    collections::{HashMap, HashSet},
};

use anyhow::Context as _;
use futures_util::{StreamExt as _, stream};
use sqlx::SqlitePool;

use crate::{OriginTrackRef, TrackFileResolver};

use super::{
    LocalLibrary, LocalPlaylistItem, LocalTrack, Mapping, MappingStatus, MappingStore,
    MatchOutcome, MatchThresholds, MergeConflict, PairKey, ReportCandidate, ReportTrack, SideItem,
    SideKey, SyncReport, TrackMetadata, UnpairedReason, UnpairedTrack, isrc::LocalIsrcs,
    load_local_tracks, select_best_match,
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
        if mapping.status == MappingStatus::Ignored {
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
    /// Lazily prepared for matching, without the ISRC.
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

    fn metadata(&self) -> Option<&TrackMetadata> {
        let track = self.track()?;
        Some(self.metadata.get_or_init(|| track.metadata(None)))
    }
}

/// A synchronizable remote track.
pub(crate) struct RemoteTrack {
    /// The remote key of the track in pairs.
    pub id: String,
    pub metadata: TrackMetadata,
}

/// A unique entry of the remote playlist.
pub(crate) struct RemoteEntry<K> {
    pub key: K,
    /// Only for synchronizable tracks.
    pub track: Option<RemoteTrack>,
    pub report: ReportTrack,
    pub status: Status,
}

/// Both playlists during pairing.
pub(crate) struct Entries<K> {
    pub local: Vec<LocalEntry>,
    pub remote: Vec<RemoteEntry<K>>,
}

impl<K> Entries<K> {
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
            if let Some(track) = &entry.track {
                entry
                    .status
                    .apply_mapping(mappings.find_by_remote(&track.id));
            }
        }
    }

    /// The items of the local playlist for planning.
    pub(crate) fn local_items(&self) -> Vec<SideItem<String>> {
        side_items(self.local.iter().map(|entry| (&entry.key, &entry.status)))
    }

    /// The items of the remote playlist for planning.
    pub(crate) fn remote_items(&self) -> Vec<SideItem<K>>
    where
        K: SideKey,
    {
        side_items(self.remote.iter().map(|entry| (&entry.key, &entry.status)))
    }

    /// Resolves the keys of local tracks.
    ///
    /// Tracks that are not contained in the local playlist are looked up
    /// in the library.
    pub(crate) fn local_track_refs(
        &self,
        keys: &[String],
        library: Option<&LocalLibrary>,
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
                    .or_else(|| library.and_then(|library| library.track_ref(key)))
                    .with_context(|| format!("unknown local track \"{key}\""))
            })
            .collect()
    }

    /// Adds the unpaired and ignored entries and the conflicts to the report.
    pub(crate) fn fill_report(
        self,
        report: &mut SyncReport,
        conflicts: Vec<MergeConflict<PairKey>>,
    ) {
        report.conflicts = conflicts;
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
}

impl SearchTerms {
    #[must_use]
    pub(crate) fn new(track: &LocalTrack) -> Self {
        Self {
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
    async fn search(&self, query: &str) -> anyhow::Result<Vec<RemoteCandidate>>;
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
/// 4. Searching the remote service for local tracks.
///
/// Finally, paired remote tracks must be available locally. New
/// automatic matches are added to `mappings`.
///
/// Returns the local library if it has been loaded.
pub(crate) async fn pair_entries<K, S>(
    params: &PairingParams<'_, S>,
    mappings: &mut MappingStore,
    entries: &mut Entries<K>,
) -> anyhow::Result<Option<LocalLibrary>>
where
    S: RemoteSearch,
{
    let isrcs = &LocalIsrcs::new(params.resolver);
    let mut library = None;

    entries.apply_mappings(mappings);
    // Read all ISRCs concurrently in advance. Almost all of them are needed
    // eventually, either for matching or for searching.
    read_open_isrcs(&entries.local, isrcs).await;
    match_within_playlists(mappings, entries, isrcs, &params.thresholds).await;
    entries.apply_mappings(mappings);
    if entries
        .remote
        .iter()
        .any(|entry| entry.status.is_open() && entry.track.is_some())
    {
        let library = load_library(params, &mut library).await?;
        match_with_library(mappings, entries, library, isrcs, &params.thresholds).await;
        entries.apply_mappings(mappings);
    }
    search_local_tracks(params, mappings, entries, isrcs).await;
    entries.apply_mappings(mappings);
    ensure_local_availability(params, entries, &mut library).await?;
    Ok(library)
}

/// Matches unpaired tracks within both playlists.
async fn match_within_playlists<K>(
    mappings: &mut MappingStore,
    entries: &Entries<K>,
    isrcs: &LocalIsrcs<'_>,
    thresholds: &MatchThresholds,
) {
    // Remote tracks that have been mapped during this pass are removed.
    let mut candidates = entries
        .remote
        .iter()
        .filter(|entry| entry.status.is_open())
        .filter_map(|entry| entry.track.as_ref())
        .filter(|track| mappings.find_by_remote(&track.id).is_none())
        .collect::<Vec<_>>();
    for entry in &entries.local {
        if candidates.is_empty() {
            break;
        }
        if !entry.status.is_open() {
            continue;
        }
        let (Some(track), Some(metadata)) = (entry.track(), entry.metadata()) else {
            continue;
        };
        if !metadata.is_matchable() {
            continue;
        }
        let select = |metadata: &TrackMetadata| {
            select_best_match(
                metadata,
                candidates.iter().map(|candidate| &candidate.metadata),
                thresholds,
            )
        };
        let mut outcome = select(metadata);
        if matches!(outcome, MatchOutcome::Unmatched) {
            continue;
        }
        // Only a shared ISRC can affect the outcome.
        if let Some(isrc) = isrcs.get(track).await {
            let metadata = metadata.clone().with_isrc(Some(&isrc));
            if candidates
                .iter()
                .any(|candidate| candidate.metadata.shares_isrc(&metadata))
            {
                outcome = select(&metadata);
            }
        }
        if let MatchOutcome::Matched { index, score } = outcome
            && mappings.insert_auto(&entry.key, &candidates[index].id, score.score)
        {
            candidates.remove(index);
        }
    }
}

/// Matches unpaired remote tracks with the local library.
async fn match_with_library<K>(
    mappings: &mut MappingStore,
    entries: &mut Entries<K>,
    library: &LocalLibrary,
    isrcs: &LocalIsrcs<'_>,
    thresholds: &MatchThresholds,
) {
    // `None` if the entry is not open or has no track.
    let outcomes = stream::iter(&entries.remote)
        .map(|entry| async move {
            match &entry.track {
                Some(track) if entry.status.is_open() => {
                    Some(library.find(&track.metadata, thresholds, isrcs).await)
                }
                _ => None,
            }
        })
        .buffered(MAX_CONCURRENT_LIBRARY_MATCHES)
        .collect::<Vec<_>>()
        .await;
    for (entry, outcome) in entries.remote.iter_mut().zip(outcomes) {
        let (Some(RemoteTrack { id, .. }), Some(outcome)) = (&entry.track, outcome) else {
            continue;
        };
        let report_candidate = |index: usize, score: f64| {
            let track = &library.tracks()[index];
            ReportCandidate {
                track: track.report_track(None, isrcs.cached(track).as_deref()),
                score,
            }
        };
        if let Some((reason, candidates)) = resolve_outcome(
            outcome,
            |index, score| mappings.insert_auto(&library.tracks()[index].key, id, score),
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

/// Reads the ISRCs of all open local tracks concurrently, in order.
async fn read_open_isrcs(entries: &[LocalEntry], isrcs: &LocalIsrcs<'_>) -> Vec<Option<String>> {
    stream::iter(entries)
        .map(|entry| async move {
            match entry.track() {
                Some(track) if entry.status.is_open() => isrcs.get(track).await,
                _ => None,
            }
        })
        .buffered(MAX_CONCURRENT_ISRC_READS)
        .collect()
        .await
}

/// An unpaired local track that is searched for.
struct SearchedTrack {
    position: usize,
    report: ReportTrack,
    terms: SearchTerms,
    metadata: TrackMetadata,
}

/// Searches the remote service for unpaired local tracks.
///
/// The searches run concurrently, but their results are applied in order.
async fn search_local_tracks<K, S>(
    params: &PairingParams<'_, S>,
    mappings: &mut MappingStore,
    entries: &mut Entries<K>,
    isrcs: &LocalIsrcs<'_>,
) where
    S: RemoteSearch,
{
    let PairingParams {
        thresholds, search, ..
    } = *params;
    let remote_name = S::SERVICE;
    let open_isrcs = read_open_isrcs(&entries.local, isrcs).await;
    let mut searched = Vec::new();
    for ((position, entry), isrc) in entries.local.iter_mut().enumerate().zip(open_isrcs) {
        if !entry.status.is_open() {
            continue;
        }
        let (Some(track), Some(metadata)) = (entry.track(), entry.metadata()) else {
            let report = ReportTrack {
                key: entry.key.clone(),
                position: Some(position),
                ..Default::default()
            };
            entry.status = Status::Unpaired(UnpairedTrack::new(report, UnpairedReason::Missing));
            continue;
        };
        let report = track.report_track(Some(position), isrc.as_deref());
        let metadata = metadata.clone().with_isrc(isrc.as_deref());
        let unpaired = if !metadata.is_matchable() {
            UnpairedTrack::new(report, UnpairedReason::InsufficientMetadata)
        } else if search.is_none() {
            UnpairedTrack::new(report, UnpairedReason::NotFound).with_message(format!(
                "not found in the {remote_name} playlist, searching is disabled"
            ))
        } else {
            searched.push(SearchedTrack {
                position,
                report,
                terms: SearchTerms::new(track),
                metadata,
            });
            continue;
        };
        entry.status = Status::Unpaired(unpaired);
    }
    let Some(search) = search.filter(|_| !searched.is_empty()) else {
        return;
    };
    log::info!(
        "Searching {remote_name} for {count} local track(s)...",
        count = searched.len()
    );
    let results = stream::iter(&searched)
        .map(|track| search_candidates(search, &track.terms, &track.metadata))
        .buffered(MAX_CONCURRENT_SEARCHES)
        .collect::<Vec<_>>()
        .await;
    for (track, result) in searched.into_iter().zip(results) {
        let SearchedTrack {
            position,
            report,
            terms: _,
            metadata,
        } = track;
        let entry = &mut entries.local[position];
        let unpaired = match result {
            Ok(candidates) => {
                let outcome = select_best_match(
                    &metadata,
                    candidates.iter().map(|candidate| &candidate.metadata),
                    &thresholds,
                );
                let Some((reason, report_candidates)) = resolve_outcome(
                    outcome,
                    |index, score| mappings.insert_auto(&entry.key, &candidates[index].id, score),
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
async fn ensure_local_availability<K, S: RemoteSearch>(
    params: &PairingParams<'_, S>,
    entries: &mut Entries<K>,
    library: &mut Option<LocalLibrary>,
) -> anyhow::Result<()> {
    let playlist_keys = entries
        .local
        .iter()
        .map(|entry| entry.key.as_str())
        .collect::<HashSet<_>>();
    for entry in &mut entries.remote {
        let Some(local_key) = entry.status.pair().map(|pair| pair.local.clone()) else {
            continue;
        };
        if playlist_keys.contains(local_key.as_str()) {
            continue;
        }
        let library = load_library(params, library).await?;
        if library.track_ref(&local_key).is_none() {
            entry.status = Status::Unpaired(
                UnpairedTrack::new(entry.report.clone(), UnpairedReason::NotFound).with_message(
                    format!("the mapped local track \"{local_key}\" is missing in the library"),
                ),
            );
        }
    }
    Ok(())
}

/// Loads the local library once.
async fn load_library<'a, S: RemoteSearch>(
    params: &PairingParams<'_, S>,
    library: &'a mut Option<LocalLibrary>,
) -> anyhow::Result<&'a LocalLibrary> {
    if library.is_none() {
        log::info!(
            "Loading local library for matching {remote_name} tracks...",
            remote_name = S::SERVICE
        );
        let tracks = load_local_tracks(params.pool)
            .await
            .context("load local library")?;
        *library = Some(LocalLibrary::new(tracks));
    }
    Ok(library.as_ref().expect("loaded"))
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
