//! Album covers from Deezer, then Discogs, for an album no other source has
//! a cover for.
//!
//! An album is matched by exact identity first: the Deezer or Discogs page
//! its MusicBrainz release links to. Without a link the source is searched
//! by artist and title, and a hit counts only when both names match and it
//! shares a track title with the album. Of several, the one whose track
//! count is closest wins. Nothing that matches means no cover, never a
//! guess. Various Artists is never searched for.
//!
//! What each source answered is kept under a key of its own, apart from the
//! Cover Art Archive's, so an album the archive has nothing for is still
//! asked about here, and a source turned on later is asked at once. A source
//! that could not answer (an outage, a timeout, a quota) is asked again
//! after [`OUTAGE_TTL_SECS`]. A Discogs token that is refused rests Discogs
//! for [`REFUSED_TTL_SECS`], says nothing about any album, and a new token
//! is tried at once.
//!
//! A page and a background fill never share a resolve, and each has a limit
//! of its own, so a bulk fill holds up no page.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use tokio::sync::Semaphore;

use droppedneedle_kernel::runtime_config::secret_sections::AdvancedSettings;
use droppedneedle_kernel::runtime_config::{Live, Secret};
use droppedneedle_library::scan::naming::{artist_name_key, without_featured};
use droppedneedle_providers::cache::CacheKey;
use droppedneedle_providers::coverart::{ArtworkBytes, EntityKind};
use droppedneedle_providers::discogs::{DiscogsClient, ReleaseCandidate};
use droppedneedle_providers::preview::{DeezerAlbum, PreviewClient};
use droppedneedle_providers::{ProviderError, RequestPriority};

use super::cache::{ArtworkCache, KeyEntry};
use super::covers::{CoverBytes, CoverLookup, CoverOrigin};
use super::remote::{ImageFetch, RemoteImages};
use super::{
    ArtworkService, Fetched, MISS_TTL_SECS, Marker, OUTAGE_TTL_SECS, UNUSABLE_TTL_SECS, WARM_WAIT,
    failure_marker,
};

/// How long Discogs rests after it refused the saved token.
pub const REFUSED_TTL_SECS: u64 = 3600;
/// Longest the lookup of an album's names and links runs, and longest one
/// source is asked, before it counts as unreachable.
const STEP_LIMIT: Duration = Duration::from_secs(45);
/// Albums looked up at once for pages.
const PAGE_PERMITS: usize = 4;
/// Albums looked up at once in the background.
const BACKGROUND_PERMITS: usize = 2;
/// Linked pages read per source.
const MAX_LINKS: usize = 2;
/// Deezer hits read per search.
const DEEZER_HITS: u32 = 25;
/// Deezer tracklists read per album.
const DEEZER_TRACKLISTS: usize = 5;
/// Discogs hits read per search, the most its client asks for.
const DISCOGS_HITS: u32 = 10;
/// Discogs releases read per album, each 2.4 seconds apart.
const DISCOGS_RELEASES: usize = 4;

/// What identifies an album at another source.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AlbumClues {
    /// The whole artist credit as printed.
    pub artist: String,
    /// Credited to Various Artists, which names no one to search for.
    pub various_artists: bool,
    /// The release's title, and its release group's where that differs.
    pub titles: Vec<String>,
    /// Its track titles.
    pub tracks: Vec<String>,
    /// How many audio tracks it has.
    pub track_count: u32,
    /// Deezer albums the release links to.
    pub deezer: Vec<u64>,
    /// Discogs releases the release links to.
    pub discogs: Vec<u64>,
}

/// Names an album for the stand-in sources. The catalog implements it over
/// its cached MusicBrainz answers.
pub trait CoverClues: Send + Sync {
    /// The clues for a release, or for the release that stands for a
    /// release group, asking MusicBrainz at `priority`. `Ok(None)` when it
    /// has no such release, `Err` when it could not answer.
    fn clues<'a>(
        &'a self,
        entity: EntityKind,
        mbid: &'a str,
        priority: RequestPriority,
    ) -> BoxFuture<'a, Result<Option<AlbumClues>, String>>;
}

/// The stand-in sources and what names an album to them.
pub struct StandIns {
    clues: Arc<dyn CoverClues>,
    deezer: PreviewClient,
    discogs: DiscogsClient,
    page_permits: Arc<Semaphore>,
    background_permits: Arc<Semaphore>,
}

impl StandIns {
    /// Albums named by `clues`, looked up through `deezer` and `discogs`.
    pub fn new(clues: Arc<dyn CoverClues>, deezer: PreviewClient, discogs: DiscogsClient) -> Self {
        Self {
            clues,
            deezer,
            discogs,
            page_permits: Arc::new(Semaphore::new(PAGE_PERMITS)),
            background_permits: Arc::new(Semaphore::new(BACKGROUND_PERMITS)),
        }
    }
}

/// One stand-in source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Deezer,
    Discogs,
}

impl Source {
    /// The source label its covers carry, and the prefix of its keys.
    const fn label(self) -> &'static str {
        match self {
            Self::Deezer => "deezer",
            Self::Discogs => "discogs",
        }
    }

    /// Cache key of what this source has for one album.
    fn key(self, entity: EntityKind, mbid: &str) -> String {
        format!("{}:{}:{mbid}", self.label(), entity.path())
    }
}

/// The cache keys of what the sources have for one album.
pub(super) fn album_keys(entity: EntityKind, mbid: &str) -> [String; 2] {
    [Source::Deezer, Source::Discogs].map(|source| source.key(entity, mbid))
}

/// Whether a cover's source label is a stand-in's.
pub fn is_stand_in(label: &str) -> bool {
    [Source::Deezer, Source::Discogs]
        .iter()
        .any(|source| source.label() == label)
}

/// The sources as the settings have them.
#[derive(Clone, Default)]
pub(super) struct Switches {
    deezer: bool,
    discogs: bool,
    /// The saved Discogs token.
    token: Option<Secret>,
}

impl Switches {
    /// The switches now, `None` when the settings do not read: no source is
    /// asked then, and nothing is said about any cover.
    pub(super) fn read(settings: &Live<AdvancedSettings>) -> Option<Self> {
        let settings = settings.read()?;
        let token = settings.discogs_token.clone();
        Some(Self {
            deezer: settings.deezer_covers_enabled,
            discogs: settings.discogs_covers_enabled,
            token: (!token.expose().trim().is_empty()).then_some(token),
        })
    }

    /// Sources whose kept covers are shown, in order.
    fn shown(&self) -> impl Iterator<Item = Source> {
        [
            (self.deezer, Source::Deezer),
            (self.discogs, Source::Discogs),
        ]
        .into_iter()
        .filter_map(|(on, source)| on.then_some(source))
    }

    /// The key that says Discogs refused the saved token.
    fn refused_key(&self) -> Option<String> {
        self.token
            .as_ref()
            .map(|token| format!("discogs:refused:{}", CacheKey::secret_tag(token.expose())))
    }

    /// Whether every source has already said it has nothing for a release or
    /// release group, read from memory.
    pub(super) fn known_missing(
        &self,
        cache: &ArtworkCache,
        entity: EntityKind,
        mbid: &str,
    ) -> bool {
        let rests = |source| {
            source == Source::Discogs
                && self
                    .refused_key()
                    .is_none_or(|refused| cache.knows_missing(&refused))
        };
        self.shown().all(|source| {
            let key = source.key(entity, mbid);
            !cache.holds(&key) && (rests(source) || cache.knows_missing(&key))
        })
    }
}

/// What the cache says about the sources for one album.
struct Standing {
    /// Sources to ask, in order.
    ask: Vec<Source>,
    /// One of the others could not answer a moment ago.
    waiting: bool,
}

/// What asking one source came to.
enum Answer {
    Found(ArtworkBytes),
    /// It has no cover for this album.
    Nothing,
    /// It answered, but not with something usable.
    Unusable,
    /// It could not be asked; try again after this many seconds.
    Unreachable(u64),
    /// Discogs refused the token.
    Refused,
}

impl From<ProviderError> for Answer {
    fn from(error: ProviderError) -> Self {
        if let ProviderError::Unauthorized { provider } | ProviderError::Forbidden { provider } =
            &error
            && *provider == droppedneedle_providers::discogs::SOURCE
        {
            return Self::Refused;
        }
        tracing::warn!(%error, "cover source did not answer");
        match failure_marker(&error) {
            Marker::Unreachable(ttl) => Self::Unreachable(ttl),
            Marker::Miss(_) => Self::Unusable,
        }
    }
}

impl From<ImageFetch> for Answer {
    fn from(fetch: ImageFetch) -> Self {
        match fetch {
            ImageFetch::Found(art) => Self::Found(art),
            ImageFetch::Unusable => Self::Unusable,
            ImageFetch::Failed => Self::Unreachable(OUTAGE_TTL_SECS),
        }
    }
}

impl ArtworkService {
    /// A stand-in cover at full size: a kept one, or one resolved in the
    /// background while the caller waits up to `wait`, with the sources
    /// asked at `priority`. Asked only once every other source has none.
    pub(super) async fn stand_in_cover(
        &self,
        entity: EntityKind,
        mbid: &str,
        wait: Duration,
        priority: RequestPriority,
    ) -> CoverLookup {
        let Some(switches) = Switches::read(&self.settings) else {
            return CoverLookup::Warming;
        };
        if let Some(cover) = self.kept_stand_in(&switches, entity, mbid).await {
            return CoverLookup::Found(cover);
        }
        let standing = self.standing(&switches, entity, mbid).await;
        if standing.ask.is_empty() {
            return if standing.waiting {
                CoverLookup::Warming
            } else {
                CoverLookup::Missing
            };
        }
        let page = priority.is_user_facing();
        let (class, permits) = if page {
            ("page", &self.stand_ins.page_permits)
        } else {
            ("background", &self.stand_ins.background_permits)
        };
        let flight_key = format!("{class}:stand-in:{}:{mbid}", entity.path());
        // A page's poll is answered at once while its resolve runs, as an
        // archive fetch does.
        if page && wait <= WARM_WAIT && self.flights.is_running(&flight_key).await {
            return CoverLookup::Warming;
        }
        let resolve = Resolve {
            stand_ins: Arc::clone(&self.stand_ins),
            images: Arc::clone(&self.images),
            cache: self.cache.clone(),
            switches,
            standing,
            entity,
            mbid: mbid.to_owned(),
            priority,
        };
        let (flights, permits) = (self.flights.clone(), Arc::clone(permits));
        // Spawned so a resolve the caller stops waiting for still lands in
        // the cache for the next request.
        let flight = tokio::spawn(async move {
            flights
                .run(&flight_key, move || async move {
                    let _permit = permits.acquire_owned().await.ok();
                    Ok(resolve.run().await)
                })
                .await
        });
        match tokio::time::timeout(wait, flight).await {
            Ok(Ok(Ok(fetched))) => fetched.lookup(),
            Ok(Ok(Err(error))) => {
                tracing::warn!(%error, "stand-in cover resolve failed");
                CoverLookup::Missing
            }
            Ok(Err(error)) => {
                tracing::error!(%error, "stand-in cover task failed");
                CoverLookup::Missing
            }
            Err(_) => CoverLookup::Warming,
        }
    }

    /// The stand-in cover for a release, else the one its release group
    /// already has. One found for the release stands for the group too
    /// when the group has none, so the pages show what the files hold.
    pub(super) async fn release_stand_in(
        &self,
        release: &str,
        group: &str,
        wait: Duration,
        priority: RequestPriority,
    ) -> CoverLookup {
        let Some(switches) = Switches::read(&self.settings) else {
            return CoverLookup::Warming;
        };
        for (entity, mbid) in album_ids(release, group) {
            if let Some(cover) = self.kept_stand_in(&switches, entity, &mbid).await {
                return CoverLookup::Found(cover);
            }
        }
        let Some((entity, mbid)) = album_ids(release, group).into_iter().next() else {
            return CoverLookup::Missing;
        };
        let found = self.stand_in_cover(entity, &mbid, wait, priority).await;
        if let CoverLookup::Found(cover) = &found
            && let Some((entity, mbid)) = album_ids("", group).into_iter().next()
        {
            let key = format!("{}:{}:{mbid}", cover.source, entity.path());
            self.cache
                .put_key(&key, &cover.hash, &cover.content_type)
                .await;
        }
        found
    }

    /// [`Self::release_stand_in`] from the cache alone: `Some(Some(cover))`
    /// when one is kept, `Some(None)` when every source is known to have
    /// none, `None` when a source would have to be asked.
    pub(super) async fn peek_release_stand_in(
        &self,
        release: &str,
        group: &str,
    ) -> Option<Option<CoverBytes>> {
        let switches = Switches::read(&self.settings)?;
        let ids = album_ids(release, group);
        for (entity, mbid) in &ids {
            if let Some(cover) = self.kept_stand_in(&switches, *entity, mbid).await {
                return Some(Some(cover));
            }
        }
        let Some((entity, mbid)) = ids.first() else {
            return Some(None);
        };
        let standing = self.standing(&switches, *entity, mbid).await;
        (standing.ask.is_empty() && !standing.waiting).then_some(None)
    }

    /// Whether the stand-ins are settled for a release group: a cover is
    /// kept, or no source needs asking now.
    pub(super) async fn stand_in_settled(&self, group: &str) -> bool {
        let Some(switches) = Switches::read(&self.settings) else {
            return true;
        };
        let entity = EntityKind::ReleaseGroup;
        self.kept_stand_in(&switches, entity, group).await.is_some()
            || self.standing(&switches, entity, group).await.ask.is_empty()
    }

    /// The first kept stand-in cover among the sources that are on.
    async fn kept_stand_in(
        &self,
        switches: &Switches,
        entity: EntityKind,
        mbid: &str,
    ) -> Option<CoverBytes> {
        for source in switches.shown() {
            let kept = self
                .cached_image(
                    &source.key(entity, mbid),
                    source.label(),
                    CoverOrigin::Remote,
                )
                .await;
            if kept.is_some() {
                return kept;
            }
        }
        None
    }

    /// Which sources to ask about an album that has no kept cover.
    async fn standing(&self, switches: &Switches, entity: EntityKind, mbid: &str) -> Standing {
        let now = self.cache.unix_now();
        let mut standing = Standing {
            ask: Vec::new(),
            waiting: false,
        };
        for source in switches.shown() {
            if source == Source::Discogs {
                let Some(refused) = switches.refused_key() else {
                    continue;
                };
                if matches!(self.cache.key(&refused).await, Some(KeyEntry::Miss { until }) if until > now)
                {
                    continue;
                }
            }
            match self.cache.key(&source.key(entity, mbid)).await {
                Some(KeyEntry::Miss { until }) if until > now => {}
                Some(KeyEntry::Unreachable { until }) if until > now => standing.waiting = true,
                _ => standing.ask.push(source),
            }
        }
        standing
    }
}

/// The valid ids of an album, the release before its group.
fn album_ids(release: &str, group: &str) -> Vec<(EntityKind, String)> {
    [
        (EntityKind::Release, release),
        (EntityKind::ReleaseGroup, group),
    ]
    .into_iter()
    .map(|(entity, mbid)| (entity, mbid.trim().to_ascii_lowercase()))
    .filter(|(_, mbid)| droppedneedle_providers::musicbrainz::is_valid_mbid(mbid))
    .collect()
}

/// One album being looked up.
struct Resolve {
    stand_ins: Arc<StandIns>,
    images: Arc<dyn RemoteImages>,
    cache: ArtworkCache,
    switches: Switches,
    standing: Standing,
    entity: EntityKind,
    mbid: String,
    priority: RequestPriority,
}

impl Resolve {
    /// Ask the open sources in order until one has the cover, keeping what
    /// each said.
    async fn run(&self) -> Fetched {
        let named = self
            .stand_ins
            .clues
            .clues(self.entity, &self.mbid, self.priority);
        let unnamed = match tokio::time::timeout(STEP_LIMIT, named).await {
            Ok(Ok(Some(clues))) => return self.ask(&clues).await,
            Ok(Ok(None)) => Fetched::Missing,
            Ok(Err(error)) => {
                tracing::debug!(mbid = %self.mbid, error, "album not named for the cover sources");
                Fetched::Unreachable
            }
            Err(_) => Fetched::Unreachable,
        };
        for source in &self.standing.ask {
            let key = source.key(self.entity, &self.mbid);
            if matches!(unnamed, Fetched::Missing) {
                self.cache.put_miss(&key, MISS_TTL_SECS).await;
            } else {
                self.cache.put_unreachable(&key, OUTAGE_TTL_SECS).await;
            }
        }
        unnamed
    }

    async fn ask(&self, clues: &AlbumClues) -> Fetched {
        let mut waiting = self.standing.waiting;
        for source in &self.standing.ask {
            let key = source.key(self.entity, &self.mbid);
            let asked = async {
                match source {
                    Source::Deezer => self.deezer(clues).await,
                    Source::Discogs => self.discogs(clues).await,
                }
            };
            let answer = match tokio::time::timeout(STEP_LIMIT, asked).await {
                Ok(Ok(answer) | Err(answer)) => answer,
                Err(_) => Answer::Unreachable(OUTAGE_TTL_SECS),
            };
            match answer {
                Answer::Found(art) => {
                    let hash = self
                        .cache
                        .put(Some(&key), art.bytes.clone(), &art.content_type)
                        .await;
                    return Fetched::Found(CoverBytes {
                        bytes: art.bytes,
                        content_type: art.content_type,
                        source: source.label().to_owned(),
                        origin: CoverOrigin::Remote,
                        hash,
                        version: None,
                    });
                }
                Answer::Nothing => self.cache.put_miss(&key, MISS_TTL_SECS).await,
                Answer::Unusable => self.cache.put_miss(&key, UNUSABLE_TTL_SECS).await,
                Answer::Unreachable(ttl) => {
                    self.cache.put_unreachable(&key, ttl).await;
                    waiting = true;
                }
                Answer::Refused => {
                    tracing::warn!(
                        "Discogs refused the saved access token; covers skip Discogs for an hour or until a new token is saved"
                    );
                    if let Some(refused) = self.switches.refused_key() {
                        self.cache.put_miss(&refused, REFUSED_TTL_SECS).await;
                    }
                }
            }
        }
        if waiting {
            Fetched::Unreachable
        } else {
            Fetched::Missing
        }
    }

    async fn picture(&self, url: &str) -> Answer {
        self.images.fetch(url, self.priority).await.into()
    }

    async fn deezer(&self, clues: &AlbumClues) -> Result<Answer, Answer> {
        let client = &self.stand_ins.deezer;
        for id in clues.deezer.iter().take(MAX_LINKS) {
            let album = client.deezer_album(*id, self.priority).await?;
            if let Some(url) = album.and_then(|album| album.cover_url) {
                return Ok(self.picture(&url).await);
            }
        }
        let wanted = Wanted::new(clues);
        for title in wanted.searches(clues) {
            let hits = client
                .deezer_album_search(&clues.artist, title, DEEZER_HITS, self.priority)
                .await?;
            for album in wanted.deezer(hits) {
                let Some(url) = &album.cover_url else {
                    continue;
                };
                let tracks = client.deezer_track_titles(album.id, self.priority).await?;
                if wanted.shares_a_track(&tracks) {
                    return Ok(self.picture(url).await);
                }
            }
        }
        Ok(Answer::Nothing)
    }

    async fn discogs(&self, clues: &AlbumClues) -> Result<Answer, Answer> {
        let client = &self.stand_ins.discogs;
        let Some(token) = &self.switches.token else {
            return Ok(Answer::Nothing);
        };
        let token = token.expose().trim();
        for id in clues.discogs.iter().take(MAX_LINKS) {
            let release = client
                .release_cover(&id.to_string(), token, self.priority)
                .await?;
            if let Some(url) = release.and_then(|release| release.picture) {
                return Ok(self.picture(&url).await);
            }
        }
        let wanted = Wanted::new(clues);
        for title in wanted.searches(clues) {
            let query = format!("{} {title}", clues.artist);
            let hits = client
                .search_releases(&query, DISCOGS_HITS, 0.0, token, self.priority)
                .await?;
            let mut best: Option<(u32, String)> = None;
            for id in wanted.discogs(hits) {
                let Some(release) = client.release_cover(&id, token, self.priority).await? else {
                    continue;
                };
                let Some(url) = release.picture else {
                    continue;
                };
                if !wanted.shares_a_track(&release.track_titles) {
                    continue;
                }
                let count = u32::try_from(release.track_titles.len()).unwrap_or(u32::MAX);
                let off = count.abs_diff(clues.track_count);
                if best.as_ref().is_none_or(|(least, _)| off < *least) {
                    best = Some((off, url));
                }
                if off == 0 {
                    break;
                }
            }
            if let Some((_, url)) = best {
                return Ok(self.picture(&url).await);
            }
        }
        Ok(Answer::Nothing)
    }
}

/// An album's names in the form they are compared in.
struct Wanted {
    artist: String,
    titles: Vec<String>,
    tracks: HashSet<String>,
    track_count: u32,
    searchable: bool,
}

impl Wanted {
    fn new(clues: &AlbumClues) -> Self {
        let keys = |names: &[String]| -> Vec<String> {
            names
                .iter()
                .map(|name| name_key(name))
                .filter(|key| !key.is_empty())
                .collect()
        };
        let (artist, titles) = (name_key(&clues.artist), keys(&clues.titles));
        let tracks: HashSet<String> = keys(&clues.tracks).into_iter().collect();
        Self {
            searchable: !clues.various_artists
                && !artist.is_empty()
                && !titles.is_empty()
                && !tracks.is_empty(),
            artist,
            titles,
            tracks,
            track_count: clues.track_count,
        }
    }

    /// The titles to search for, none when a hit could not be proved. Two
    /// that compare the same are one search.
    fn searches<'a>(&self, clues: &'a AlbumClues) -> Vec<&'a str> {
        let mut seen = HashSet::new();
        clues
            .titles
            .iter()
            .filter(|_| self.searchable)
            .map(String::as_str)
            .filter(|title| seen.insert(name_key(title)))
            .collect()
    }

    fn names(&self, artist: &str, title: &str) -> bool {
        name_key(artist) == self.artist && self.titles.contains(&name_key(title))
    }

    fn shares_a_track(&self, titles: &[String]) -> bool {
        titles
            .iter()
            .any(|title| self.tracks.contains(&name_key(title)))
    }

    /// The hits by this artist under this title, closest track count first.
    fn deezer(&self, hits: Vec<DeezerAlbum>) -> Vec<DeezerAlbum> {
        let mut hits: Vec<DeezerAlbum> = hits
            .into_iter()
            .filter(|hit| self.names(&hit.artist_name, &hit.title))
            .collect();
        hits.sort_by_key(|hit| {
            hit.track_count
                .map_or(u32::MAX, |count| count.abs_diff(self.track_count))
        });
        hits.truncate(DEEZER_TRACKLISTS);
        hits
    }

    /// The releases to read among the hits by this artist under this title.
    /// A hit carries no track count, so each master is tried once before a
    /// second pressing of any.
    fn discogs(&self, hits: Vec<ReleaseCandidate>) -> Vec<String> {
        let mut masters = HashSet::new();
        let (mut first, again): (Vec<_>, Vec<_>) = hits
            .into_iter()
            .filter(|hit| self.names(discogs_artist(&hit.artist_name), &hit.title))
            .partition(|hit| match hit.master_id.as_deref() {
                None | Some("0") => true,
                Some(master) => masters.insert(master.to_owned()),
            });
        first.extend(again);
        first.truncate(DISCOGS_RELEASES);
        first.into_iter().map(|hit| hit.release_id).collect()
    }
}

/// A Discogs artist without the marks Discogs adds: the number that tells
/// two artists of one name apart ("Nirvana (2)") and the star of a name
/// variation ("Nirvana*").
fn discogs_artist(name: &str) -> &str {
    let name = name.trim().trim_end_matches('*').trim_end();
    match name.rsplit_once(" (") {
        Some((artist, number))
            if number.strip_suffix(')').is_some_and(|number| {
                !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
            }) =>
        {
            artist
        }
        _ => name,
    }
}

/// What two names share when they are one name: capitals, accents of Latin
/// letters, spacing, punctuation, "&" for "and" and a featured artist aside.
/// A leading "The" counts: "Burning Sensations" and "The Burning Sensations"
/// are two bands. A name of nothing but punctuation is compared as it is.
fn name_key(name: &str) -> String {
    let folded = artist_name_key(&without_featured(name).replace('&', " and "));
    let letters: String = folded.chars().filter(|ch| ch.is_alphanumeric()).collect();
    if letters.is_empty() { folded } else { letters }
}

#[cfg(test)]
mod tests {
    use super::{discogs_artist, name_key};

    #[test]
    fn names_match_past_spelling_but_not_past_the_words() {
        for (a, b) in [
            ("Sigur Rós", "SIGUR ROS"),
            ("Mr. Bungle", "Mr Bungle"),
            ("Simon & Garfunkel", "Simon and Garfunkel"),
            ("Under Pressure (feat. David Bowie)", "Under Pressure"),
            ("!!!", "!!!"),
        ] {
            assert_eq!(name_key(a), name_key(b), "{a} is {b}");
        }
        for (a, b) in [
            ("Burning Sensations", "The Burning Sensations"),
            ("Paradise Lost", "Paradise Lost (Live)"),
            ("!!!", "???"),
        ] {
            assert_ne!(name_key(a), name_key(b), "{a} is not {b}");
        }
    }

    #[test]
    fn discogs_marks_are_not_part_of_an_artists_name() {
        for (raw, name) in [
            ("Nirvana (2)", "Nirvana"),
            ("Nirvana*", "Nirvana"),
            ("Sunn O)))", "Sunn O)))"),
            ("Live (Band)", "Live (Band)"),
        ] {
            assert_eq!(discogs_artist(raw), name);
        }
    }
}
