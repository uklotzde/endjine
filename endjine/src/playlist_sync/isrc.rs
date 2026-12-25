// SPDX-FileCopyrightText: The endjine authors
// SPDX-License-Identifier: MPL-2.0

//! ISRCs of local tracks, read from their audio files.

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use tokio::sync::OnceCell;

use crate::{TrackFileResolver, read_audio_file_isrc};

use super::LocalTrack;

/// ISRCs of local tracks, read lazily from their files.
///
/// Shared by the playlist entries and the library, so that
/// each file is read at most once, even if requested concurrently.
pub(crate) struct LocalIsrcs<'a> {
    resolver: &'a TrackFileResolver,
    by_key: RefCell<HashMap<String, Rc<OnceCell<Option<String>>>>>,
}

impl<'a> LocalIsrcs<'a> {
    pub(crate) fn new(resolver: &'a TrackFileResolver) -> Self {
        Self {
            resolver,
            by_key: RefCell::default(),
        }
    }

    /// Reads the ISRC of a track once.
    pub(crate) async fn get(&self, track: &LocalTrack) -> Option<String> {
        let isrc = Rc::clone(
            self.by_key
                .borrow_mut()
                .entry(track.key.clone())
                .or_default(),
        );
        isrc.get_or_init(|| read_local_isrc(self.resolver, track))
            .await
            .clone()
    }

    /// The ISRC of a track, if it has already been read.
    pub(crate) fn cached(&self, track: &LocalTrack) -> Option<String> {
        self.by_key.borrow().get(&track.key)?.get()?.clone()
    }
}

/// Reads the ISRC from the audio file of a track.
///
/// The file is read on a blocking thread.
async fn read_local_isrc(resolver: &TrackFileResolver, track: &LocalTrack) -> Option<String> {
    let path = track.path.as_deref()?;
    let file_path = resolver
        .resolve(path)
        .inspect_err(|err| log::debug!("Failed to resolve track path \"{path}\": {err:#}"))
        .ok()?;
    let result = tokio::task::spawn_blocking({
        let file_path = file_path.clone();
        move || read_audio_file_isrc(&file_path)
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    result
        .inspect_err(|err| {
            log::debug!(
                "Failed to read ISRC from file \"{}\": {err:#}",
                file_path.display()
            );
        })
        .ok()
        .flatten()
}
