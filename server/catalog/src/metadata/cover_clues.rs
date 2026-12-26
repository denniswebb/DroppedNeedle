//! What names an album to the stand-in cover sources: its credit, titles
//! and tracks, and the Deezer and Discogs pages its MusicBrainz release
//! links to.
//!
//! One release lookup answers all of it and is cached like every release
//! lookup, so a cover asked for again costs MusicBrainz nothing for a week.

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};

use droppedneedle_providers::coverart::EntityKind;
use droppedneedle_providers::musicbrainz::{Criticality, MbRelease, Relation};
use droppedneedle_providers::{CacheKey, Fetched, Policy, RequestPriority, Source};

use super::error::CatalogError;
use super::models::audio_track_count;
use super::{Catalog, mapping, mb_error};
use crate::artwork::stand_in::{AlbumClues, CoverClues};
use crate::discover::queue::build::VARIOUS_ARTISTS_MBID;

const INCLUDES: [&str; 4] = ["artist-credits", "recordings", "release-groups", "url-rels"];

/// The cached projection of the lookup.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReleaseClues {
    artist: String,
    various_artists: bool,
    titles: Vec<String>,
    tracks: Vec<String>,
    track_count: u32,
    deezer: Vec<u64>,
    discogs: Vec<u64>,
}

impl ReleaseClues {
    fn from_wire(release: &MbRelease) -> Self {
        let mut titles: Vec<String> = Vec::new();
        let group = release.release_group.as_ref();
        for title in [
            release.title.as_ref(),
            group.and_then(|group| group.title.as_ref()),
        ]
        .into_iter()
        .flatten()
        {
            if !title.trim().is_empty() && !titles.contains(title) {
                titles.push(title.clone());
            }
        }
        let tracks = release.media.iter().flat_map(|medium| {
            medium
                .tracks
                .iter()
                .map(move |track| (medium.format.as_deref(), track))
        });
        Self {
            artist: mapping::full_credit(&release.artist_credit),
            various_artists: release.artist_credit.iter().any(|credit| {
                credit.artist.id.eq_ignore_ascii_case(VARIOUS_ARTISTS_MBID)
                    || credit
                        .artist
                        .name
                        .trim()
                        .eq_ignore_ascii_case("Various Artists")
            }),
            titles,
            track_count: audio_track_count(tracks.clone().map(|(format, _)| format)),
            tracks: tracks
                .filter_map(|(_, track)| track.display_title())
                .map(str::to_owned)
                .collect(),
            deezer: linked_ids(&release.relations, "deezer.com", "album"),
            discogs: linked_ids(&release.relations, "discogs.com", "release"),
        }
    }
}

/// The ids in current links to `host`'s `kind` pages, such as
/// `https://www.deezer.com/en/album/302127` and
/// `https://www.discogs.com/release/249504-Rick-Astley`.
fn linked_ids(relations: &[Relation], host: &str, kind: &str) -> Vec<u64> {
    let mut ids = Vec::new();
    for relation in relations.iter().filter(|relation| !relation.ended) {
        let Some(url) = relation.url.as_ref().and_then(|url| {
            droppedneedle_providers::executor::Url::parse(url.resource.trim()).ok()
        }) else {
            continue;
        };
        if url.domain().map(|domain| domain.trim_start_matches("www.")) != Some(host) {
            continue;
        }
        let id = url
            .path_segments()
            .and_then(|mut segments| {
                segments.find(|segment| *segment == kind)?;
                segments.next()
            })
            .and_then(|segment| segment.split('-').next())
            .and_then(|id| id.parse().ok());
        if let Some(id) = id
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }
    ids
}

impl Catalog {
    /// Cache key of a release's cover clues.
    pub(super) fn cover_clues_key(&self, mbid: &str) -> CacheKey {
        let (_, namespace) = self.upstream().musicbrainz(RequestPriority::UserInitiated);
        CacheKey::new(
            Source::MusicBrainz,
            &[&namespace, "release-cover-clues", mbid],
        )
    }

    async fn release_cover_clues(
        &self,
        mbid: &str,
        priority: RequestPriority,
    ) -> Result<Option<ReleaseClues>, CatalogError> {
        let catalog = self.clone();
        let id = mbid.to_owned();
        self.cached(
            &self.cover_clues_key(mbid),
            Policy::MUSICBRAINZ_ENTITY,
            priority,
            move |priority| async move {
                let (client, _) = catalog.upstream().musicbrainz(priority);
                let found = client
                    .lookup_release(&id, &INCLUDES, Criticality::IdentityCritical)
                    .await
                    .map_err(mb_error)?;
                Ok(match found {
                    None => Fetched::Missing,
                    Some(lookup) => Fetched::Found(ReleaseClues::from_wire(&lookup.entity)),
                })
            },
        )
        .await
    }
}

/// [`CoverClues`] over the catalog's cached lookups.
pub struct CatalogCoverClues(pub Catalog);

impl CoverClues for CatalogCoverClues {
    fn clues<'a>(
        &'a self,
        entity: EntityKind,
        mbid: &'a str,
        priority: RequestPriority,
    ) -> BoxFuture<'a, Result<Option<AlbumClues>, String>> {
        Box::pin(async move {
            let release = match entity {
                EntityKind::Release => Some(mbid.to_owned()),
                EntityKind::ReleaseGroup => self
                    .0
                    .shown_edition(mbid, priority)
                    .await
                    .map_err(|error| error.to_string())?,
            };
            let Some(release) = release else {
                return Ok(None);
            };
            let clues = self
                .0
                .release_cover_clues(&release, priority)
                .await
                .map_err(|error| error.to_string())?;
            Ok(clues.map(|clues| AlbumClues {
                artist: clues.artist,
                various_artists: clues.various_artists,
                titles: clues.titles,
                tracks: clues.tracks,
                track_count: clues.track_count,
                deezer: clues.deezer,
                discogs: clues.discogs,
            }))
        })
    }
}
