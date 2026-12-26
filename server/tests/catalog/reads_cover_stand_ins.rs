//! Album covers from Deezer and Discogs: when they are asked, which album of
//! theirs counts as ours, and what a source that could not answer leaves
//! behind.

use std::sync::{Arc, Mutex};

use droppedneedle_catalog::artwork::cache::{ArtworkCache, KeyEntry};
use droppedneedle_catalog::artwork::covers::{
    CoverArt as _, CoverBytes, CoverLookup, CoverRefreshOutcome, RefreshCoverTarget,
};
use droppedneedle_catalog::artwork::local::LocalArtwork;
use droppedneedle_catalog::artwork::stand_in::{
    AlbumClues, CoverClues, REFUSED_TTL_SECS, StandIns,
};
use droppedneedle_catalog::artwork::{ArtworkService, MISS_TTL_SECS, OUTAGE_TTL_SECS};
use droppedneedle_catalog::metadata::cover_clues::CatalogCoverClues;
use droppedneedle_catalog::metadata::upstream::Upstream;
use droppedneedle_kernel::db::DbRuntime;
use droppedneedle_kernel::runtime_config::Secret;
use droppedneedle_kernel::runtime_config::secret_sections::AdvancedSettings;
use droppedneedle_kernel::test_support::ManualClock;
use droppedneedle_providers::coverart::{COVER_ART_ARCHIVE_BASE, EntityKind};
use droppedneedle_providers::test_support::ScriptedWire;
use droppedneedle_providers::{ProviderEndpoints, Providers, RequestPriority};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::reads_artwork::{NoArtistImages, solid_png};
use crate::common::ScratchDir;
use crate::common::bundles::TestCatalogSettings;

const RELEASE: &str = "0a1b2c3d-0000-4000-8000-00000000000e";
const GROUP: &str = "0a1b2c3d-0000-4000-8000-00000000000f";
const NOW_SECS: u64 = 1_798_000_000;

const DEEZER: &str = "http://fake/deezer";
const DISCOGS: &str = "http://fake/discogs";
const DEEZER_CDN: &str = "https://cdn-images.dzcdn.net";
const DISCOGS_PICTURE: &str = "https://i.discogs.com/front.jpeg";

/// The Herd's "Paradise Lost" in Deezer, recorded: the 12-track album, the
/// 2-track single of the same name, and another band's "Paradise Lost".
const DEEZER_EDITIONS: &str = include_str!("../fixtures/deezer/search_album_editions.json");
const HERD_ALBUM: (u64, &str) = (1_048_560_002, "1252091cb34275141ffe4194bb367d2f");
const HERD_SINGLE: (u64, &str) = (1_050_533_622, "8b79be583342e38f27029cbd1f399a63");

/// Clues a test sets, or none because MusicBrainz is out.
struct SetClues(Mutex<Result<AlbumClues, String>>);

impl CoverClues for SetClues {
    fn clues<'a>(
        &'a self,
        _entity: EntityKind,
        _mbid: &'a str,
        _priority: RequestPriority,
    ) -> BoxFuture<'a, Result<Option<AlbumClues>, String>> {
        Box::pin(async { self.0.lock().unwrap().clone().map(Some) })
    }
}

fn clues(artist: &str, title: &str, tracks: &[&str]) -> AlbumClues {
    AlbumClues {
        artist: artist.to_owned(),
        titles: vec![title.to_owned()],
        tracks: tracks.iter().map(|track| (*track).to_owned()).collect(),
        track_count: u32::try_from(tracks.len()).unwrap(),
        ..AlbumClues::default()
    }
}

fn herd_album() -> AlbumClues {
    AlbumClues {
        track_count: 12,
        ..clues("The Herd", "Paradise Lost", &["Paradise Lost", "Sad"])
    }
}

/// An album service over a scripted Cover Art Archive, Deezer and Discogs.
/// The archive has nothing unless a test says so.
struct Rig {
    wire: Arc<ScriptedWire>,
    providers: Arc<Providers>,
    clock: Arc<ManualClock>,
    clues: Arc<SetClues>,
    runtime: DbRuntime,
    dir: ScratchDir,
}

impl Rig {
    async fn new(clues: AlbumClues) -> Self {
        Self::with_archive(clues, false).await
    }

    async fn with_archive(clues: AlbumClues, has_cover: bool) -> Self {
        let dir = ScratchDir::new("cover-stand-ins");
        let runtime = crate::common::scratch_runtime(&dir.join("app.db")).await;
        let wire = Arc::new(ScriptedWire::new());
        let providers = Arc::new(Providers::unpaced_at(
            wire.clone(),
            ProviderEndpoints {
                coverart: COVER_ART_ARCHIVE_BASE.to_owned(),
                deezer: DEEZER.to_owned(),
                deezer_images: DEEZER_CDN.to_owned(),
                discogs: DISCOGS.to_owned(),
                musicbrainz: "http://fake/mb".to_owned(),
                ..ProviderEndpoints::closed()
            },
        ));
        for (kind, mbid) in [("release", RELEASE), ("release-group", GROUP)] {
            for file in ["front", "front-500", "front-1200"] {
                let (status, body) = if has_cover {
                    (200, solid_png([9, 9, 9], 4))
                } else {
                    (404, Vec::new())
                };
                let headers = [("content-type", "image/png")];
                wire.answer(&archive_url(kind, mbid, file), status, &headers, body);
            }
        }
        let rig = Self {
            wire,
            providers,
            clock: Arc::new(ManualClock::at(i64::try_from(NOW_SECS * 1000).unwrap())),
            clues: Arc::new(SetClues(Mutex::new(Ok(clues)))),
            runtime,
            dir,
        };
        rig.picture(DISCOGS_PICTURE, 3);
        rig
    }

    fn cache(&self) -> ArtworkCache {
        ArtworkCache::new(self.dir.join("covers"), 1024 * 1024, self.clock.clone())
    }

    fn service(&self, settings: AdvancedSettings) -> ArtworkService {
        self.service_naming(settings, self.clues.clone())
    }

    fn service_naming(
        &self,
        settings: AdvancedSettings,
        clues: Arc<dyn CoverClues>,
    ) -> ArtworkService {
        let config = crate::common::config_store(&self.dir.join("settings"));
        config.save_secret_blocking(settings).unwrap();
        ArtworkService::new(
            self.cache(),
            LocalArtwork::new(self.runtime.db().clone()),
            Arc::new(self.providers.coverart.clone()),
            config.live(),
            Arc::new(self.providers.images.clone()),
            Arc::new(NoArtistImages),
            StandIns::new(
                clues,
                self.providers.previews.clone(),
                self.providers.discogs.clone(),
            ),
        )
    }

    fn json(&self, url: &str, status: u16, body: &Value) {
        self.wire.answer(url, status, &[], body.to_string());
    }

    /// Serve a picture `side` pixels a side at `url`.
    fn picture(&self, url: &str, side: u32) {
        self.wire.answer(
            url,
            200,
            &[("content-type", "image/png")],
            solid_png([9, 9, 9], side),
        );
    }

    /// Deezer's hits for every search.
    fn deezer_hits(&self, hits: &[(u64, &str, &str, u32)]) {
        let data: Vec<Value> = hits
            .iter()
            .map(|(id, artist, title, tracks)| {
                self.picture(&deezer_picture(&id.to_string()), 2);
                json!({
                    "id": id, "title": title, "nb_tracks": tracks,
                    "artist": { "id": 7, "name": artist },
                    "cover_xl": deezer_picture(&id.to_string()),
                })
            })
            .collect();
        self.json(
            &format!("{DEEZER}/search/album"),
            200,
            &json!({ "data": data, "total": data.len() }),
        );
    }

    fn deezer_tracks(&self, id: u64, titles: &[&str]) {
        let data: Vec<Value> = titles
            .iter()
            .enumerate()
            .map(|(at, title)| json!({ "id": at + 1, "title": title, "title_short": title }))
            .collect();
        self.json(
            &format!("{DEEZER}/album/{id}/tracks"),
            200,
            &json!({ "data": data, "total": data.len() }),
        );
    }

    fn discogs_hits(&self, hits: &[(u64, &str)]) {
        let results: Vec<Value> = hits
            .iter()
            .map(|(id, title)| json!({ "id": id, "title": title, "type": "release" }))
            .collect();
        self.json(
            &format!("{DISCOGS}/database/search"),
            200,
            &json!({ "results": results }),
        );
    }

    /// Discogs release `id` with a back cover listed before its front.
    fn discogs_release(&self, id: u64, tracks: &[&str], front: &str) {
        let tracklist: Vec<Value> = tracks
            .iter()
            .map(|title| json!({ "position": "1", "type_": "track", "title": title }))
            .collect();
        self.json(
            &format!("{DISCOGS}/releases/{id}"),
            200,
            &json!({
                "id": id, "title": "Paradise Lost", "tracklist": tracklist,
                "images": [
                    { "type": "secondary", "uri": "https://i.discogs.com/back.jpeg" },
                    { "type": "primary", "uri": front },
                ],
            }),
        );
    }

    /// Addresses asked since request `from`, the archive's left out.
    fn asked(&self, from: usize) -> Vec<String> {
        self.wire.sent()[from..]
            .iter()
            .map(|sent| sent.url.to_string())
            .filter(|url| !url.starts_with(COVER_ART_ARCHIVE_BASE))
            .collect()
    }

    fn sent(&self) -> usize {
        self.wire.sent().len()
    }
}

fn archive_url(kind: &str, mbid: &str, file: &str) -> String {
    format!("{COVER_ART_ARCHIVE_BASE}/{kind}/{mbid}/{file}")
}

fn deezer_picture(hash: &str) -> String {
    format!("{DEEZER_CDN}/images/cover/{hash}/1000x1000-000000-80-0-0.jpg")
}

fn with_token(token: &str) -> AdvancedSettings {
    AdvancedSettings {
        discogs_token: Secret::new(token),
        ..AdvancedSettings::default()
    }
}

/// The cover an import embeds, `Err` while a source could not answer.
async fn embedded(service: &ArtworkService) -> Result<Option<CoverBytes>, ()> {
    service
        .front_cover(RELEASE, GROUP, None, RequestPriority::BackgroundSync)
        .await
        .map_err(|_| ())
}

async fn embedded_source(service: &ArtworkService) -> Option<String> {
    embedded(service)
        .await
        .expect("every source answered")
        .map(|cover| cover.source)
}

/// The cover the pages show for the album.
async fn shown(service: &ArtworkService) -> CoverLookup {
    service.release_group_cover(GROUP, Some("500")).await
}

/// The archive's cover, then a kept TheAudioDB thumbnail, then Deezer, then
/// Discogs: each is asked only when every one before it has none, by the
/// page and by an import alike.
#[tokio::test]
async fn deezer_then_discogs_come_after_every_other_source() {
    let everything = || async {
        let rig = Rig::new(herd_album()).await;
        rig.deezer_hits(&[(HERD_ALBUM.0, "The Herd", "Paradise Lost", 12)]);
        rig.deezer_tracks(HERD_ALBUM.0, &["Paradise Lost"]);
        rig.discogs_hits(&[(5, "The Herd (2) - Paradise Lost")]);
        rig.discogs_release(5, &["Paradise Lost"], DISCOGS_PICTURE);
        rig
    };

    let rig = Rig::with_archive(herd_album(), true).await;
    let service = rig.service(with_token("t"));
    assert_eq!(
        embedded_source(&service).await.as_deref(),
        Some("cover-art-archive")
    );
    assert!(
        matches!(shown(&service).await, CoverLookup::Found(cover) if cover.source == "cover-art-archive")
    );
    assert_eq!(rig.asked(0), Vec::<String>::new());

    let rig = everything().await;
    rig.cache()
        .put(
            Some(&format!("audiodb:release-group:{GROUP}")),
            solid_png([1, 2, 3], 5),
            "image/png",
        )
        .await;
    let service = rig.service(with_token("t"));
    assert_eq!(embedded_source(&service).await.as_deref(), Some("audiodb"));
    assert!(
        matches!(shown(&service).await, CoverLookup::Found(cover) if cover.source == "audiodb")
    );
    assert_eq!(rig.asked(0), Vec::<String>::new());

    let rig = everything().await;
    let service = rig.service(with_token("t"));
    assert_eq!(embedded_source(&service).await.as_deref(), Some("deezer"));
    assert!(
        rig.asked(0).iter().all(|url| !url.contains("discogs")),
        "Discogs is not asked once Deezer has the cover"
    );
    let sent = rig.sent();
    assert!(
        matches!(shown(&service).await, CoverLookup::Found(cover) if cover.source == "deezer"),
        "the page shows what the files hold"
    );
    assert_eq!(rig.asked(sent), Vec::<String>::new(), "from the cache");

    let rig = everything().await;
    let service = rig.service(AdvancedSettings {
        deezer_covers_enabled: false,
        ..with_token("t")
    });
    assert_eq!(embedded_source(&service).await.as_deref(), Some("discogs"));
    assert!(rig.asked(0).iter().all(|url| !url.contains("deezer")));

    let rig = everything().await;
    let service = rig.service(AdvancedSettings {
        deezer_covers_enabled: false,
        discogs_covers_enabled: false,
        ..with_token("t")
    });
    assert_eq!(embedded_source(&service).await, None);
    assert_eq!(rig.asked(0), Vec::<String>::new(), "both are off");
}

/// A page MusicBrainz links the release to is the album whatever it is
/// called there, so its picture is used with no search. A Various Artists
/// album is covered that way and never searched for.
#[tokio::test]
async fn a_linked_page_is_used_without_a_search() {
    let various = |deezer: Vec<u64>, discogs: Vec<u64>| AlbumClues {
        various_artists: true,
        deezer,
        discogs,
        ..clues("Various Artists", "Now 5", &["One"])
    };

    let rig = Rig::new(various(vec![302_127], vec![])).await;
    rig.picture(&deezer_picture("linked"), 2);
    rig.json(
        &format!("{DEEZER}/album/302127"),
        200,
        &json!({ "id": 302127, "title": "Another name", "cover_xl": deezer_picture("linked") }),
    );
    let found = embedded_source(&rig.service(with_token("t"))).await;
    assert_eq!(found.as_deref(), Some("deezer"));
    assert_eq!(
        rig.asked(0),
        vec![format!("{DEEZER}/album/302127"), deezer_picture("linked")]
    );

    let rig = Rig::new(various(vec![], vec![249_504])).await;
    rig.discogs_release(249_504, &[], DISCOGS_PICTURE);
    let found = embedded_source(&rig.service(with_token("t"))).await;
    assert_eq!(found.as_deref(), Some("discogs"));
    assert_eq!(
        rig.asked(0),
        vec![
            format!("{DISCOGS}/releases/249504"),
            DISCOGS_PICTURE.to_owned()
        ],
        "the primary picture, not the first"
    );

    let rig = Rig::new(various(vec![], vec![])).await;
    assert_eq!(embedded_source(&rig.service(with_token("t"))).await, None);
    assert_eq!(rig.asked(0), Vec::<String>::new());
}

/// The clues are read from the release's own MusicBrainz lookup: its Deezer
/// and Discogs pages, current links only, and whether it is a Various
/// Artists album.
#[tokio::test]
async fn musicbrainz_links_name_the_pages() {
    let link = |url: &str, ended: bool| {
        json!({
            "type": "free streaming", "type-id": "08445ccf-7b99-4438-9f9a-fb9ac18099ee",
            "target-type": "url", "ended": ended,
            "url": { "id": GROUP, "resource": url },
        })
    };
    let mut release: Value = serde_json::from_str(include_str!(
        "../fixtures/musicbrainz/release_standard.json"
    ))
    .unwrap();
    release["id"] = json!(RELEASE);
    release["relations"] = json!([
        link("https://www.deezer.com/album/1", true),
        link("https://www.deezer.com/artist/2", false),
        link("https://example.com/album/3", false),
        link("https://www.deezer.com/en/album/302127", false),
        link("https://www.discogs.com/master/4", false),
        link("https://www.discogs.com/release/249504-Night-Shift", false),
    ]);

    let rig = Rig::new(AlbumClues::default()).await;
    let platform = crate::common::TestPlatform::on(rig.runtime.db(), &rig.dir)
        .build()
        .await;
    rig.json(&format!("http://fake/mb/release/{RELEASE}"), 200, &release);
    let catalog = super::reads_catalog::catalog_on(
        Upstream::new(
            rig.providers.clone(),
            Arc::new(TestCatalogSettings::mirror("http://fake/mb")),
            crate::common::listening_store(&platform),
        ),
        &rig.dir,
    );
    let port = CatalogCoverClues(catalog);
    for _ in 0..2 {
        let found = port
            .clues(
                EntityKind::Release,
                RELEASE,
                RequestPriority::BackgroundSync,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.artist, "The Lanterns");
        assert_eq!(found.titles, vec!["Night Shift".to_owned()]);
        assert_eq!(found.track_count, 4);
        assert!(found.tracks.contains(&"Lamplight".to_owned()));
        assert!(!found.various_artists);
        assert_eq!(
            (found.deezer, found.discogs),
            (vec![302_127], vec![249_504])
        );
    }
    assert_eq!(rig.sent(), 1, "one lookup, then the cache");
}

/// A search hit counts only when artist and title are the album's and it
/// has one of its tracks. Of several, the closest track count wins: Deezer
/// lists The Herd's album and single under one name.
#[tokio::test]
async fn a_search_hit_must_be_the_same_album() {
    let deezer_only = AdvancedSettings::default;

    // The 1983 band is not "The Burning Sensations", even with a song of
    // the same name on it.
    let rig = Rig::new(clues(
        "Burning Sensations",
        "Burning Sensations",
        &["Belly of the Whale"],
    ))
    .await;
    rig.deezer_hits(&[
        (
            117_518_632,
            "The Burning Sensations",
            "The Burning Sensations",
            8,
        ),
        (9_487_396, "The New String Theory", "Burning Sensations", 5),
        (
            157_900_422,
            "Burning Sensations",
            "Belly of the Whale (80's Version)",
            1,
        ),
    ]);
    for id in [117_518_632, 9_487_396, 157_900_422] {
        rig.deezer_tracks(id, &["Belly of the Whale"]);
    }
    assert_eq!(embedded_source(&rig.service(deezer_only())).await, None);
    assert_eq!(
        rig.asked(0).len(),
        1,
        "no hit is close enough to read its tracks"
    );

    // Same names, none of our tracks: another band of that name.
    let rig = Rig::new(herd_album()).await;
    rig.deezer_hits(&[(8, "The Herd", "Paradise Lost", 12)]);
    rig.deezer_tracks(8, &["Something Else"]);
    assert_eq!(embedded_source(&rig.service(deezer_only())).await, None);

    for (track_count, (_, picture)) in [(12, HERD_ALBUM), (2, HERD_SINGLE)] {
        let rig = Rig::new(AlbumClues {
            track_count,
            ..herd_album()
        })
        .await;
        rig.wire
            .answer(&format!("{DEEZER}/search/album"), 200, &[], DEEZER_EDITIONS);
        for (id, picture) in [HERD_ALBUM, HERD_SINGLE] {
            rig.deezer_tracks(id, &["Paradise Lost"]);
            rig.picture(&deezer_picture(picture), 2);
        }
        let found = embedded_source(&rig.service(deezer_only())).await;
        assert_eq!(found.as_deref(), Some("deezer"));
        assert_eq!(
            rig.asked(0).last(),
            Some(&deezer_picture(picture)),
            "{track_count} tracks"
        );
    }

    // Discogs says the count only on the release itself.
    let rig = Rig::new(AlbumClues {
        track_count: 2,
        ..herd_album()
    })
    .await;
    rig.discogs_hits(&[
        (1, "Symphony X - Paradise Lost"),
        (2, "The Herd - Paradise Lost"),
        (3, "The Herd* - Paradise Lost"),
    ]);
    rig.discogs_release(
        2,
        &["Paradise Lost", "Sad", "I Can Fly"],
        "https://i.discogs.com/album.jpeg",
    );
    rig.discogs_release(3, &["Paradise Lost", "Come On"], DISCOGS_PICTURE);
    let found = embedded_source(&rig.service(AdvancedSettings {
        deezer_covers_enabled: false,
        ..with_token("t")
    }))
    .await;
    assert_eq!(found.as_deref(), Some("discogs"));
    let asked = rig.asked(0);
    assert_eq!(asked.last().map(String::as_str), Some(DISCOGS_PICTURE));
    assert!(!asked.contains(&format!("{DISCOGS}/releases/1")));
}

/// Deezer answers 200 with an error object when over quota, and any source
/// can be down: neither is "no cover", so the album is asked about again
/// once the pause is up, not a week later.
#[tokio::test]
async fn a_source_that_could_not_answer_is_not_a_missing_cover() {
    let quota = json!({ "error": {
        "type": "Exception", "message": "Quota limit exceeded", "code": 4
    } });
    for (name, status, body) in [("quota", 200, quota), ("outage", 503, json!({}))] {
        let rig = Rig::new(herd_album()).await;
        // No wait between the executor's retries.
        rig.wire.answer(
            &format!("{DEEZER}/search/album"),
            status,
            &[("retry-after", "0")],
            body.to_string(),
        );
        let service = rig.service(AdvancedSettings::default());
        assert!(embedded(&service).await.is_err(), "{name}: not known yet");
        let marker = rig.cache().key(&format!("deezer:release:{RELEASE}")).await;
        assert!(
            matches!(marker, Some(KeyEntry::Unreachable { until }) if until < NOW_SECS + 600),
            "{name}: {marker:?}"
        );
        assert!(
            !service.known_missing().release_group_cover(GROUP),
            "{name}: the page still asks"
        );
    }

    // MusicBrainz out: the album cannot be named, which says nothing about
    // its cover.
    let rig = Rig::new(herd_album()).await;
    let service = rig.service(AdvancedSettings::default());
    let named = std::mem::replace(
        &mut *rig.clues.0.lock().unwrap(),
        Err("MusicBrainz did not answer".to_owned()),
    );
    assert!(embedded(&service).await.is_err());
    *rig.clues.0.lock().unwrap() = named;
    rig.deezer_hits(&[(8, "The Herd", "Paradise Lost", 12)]);
    rig.deezer_tracks(8, &["Sad"]);
    rig.clock
        .advance(i64::try_from((OUTAGE_TTL_SECS + 1) * 1000).unwrap());
    assert_eq!(embedded_source(&service).await.as_deref(), Some("deezer"));
}

/// An album remembered as having no cover before these sources existed is
/// asked about at once. What they say is then remembered for the week, and a
/// source turned on later is still asked.
#[tokio::test]
async fn an_album_already_known_to_have_none_is_asked_about_at_once() {
    let rig = Rig::new(herd_album()).await;
    for key in [
        format!("caa:release-group:{GROUP}:500"),
        format!("caa:release-group:{GROUP}:miss"),
    ] {
        rig.cache().put_miss(&key, MISS_TTL_SECS).await;
    }
    rig.deezer_hits(&[]);
    let service = rig.service(AdvancedSettings::default());
    assert!(!service.release_group_cover_cached(GROUP).await);
    assert!(matches!(shown(&service).await, CoverLookup::Missing));
    assert_eq!(
        rig.asked(0)
            .iter()
            .map(|url| url.split('?').next().unwrap().to_owned())
            .collect::<Vec<_>>(),
        vec![format!("{DEEZER}/search/album")]
    );
    let sent = rig.sent();
    assert!(service.release_group_cover_cached(GROUP).await);
    assert!(matches!(shown(&service).await, CoverLookup::Missing));
    assert_eq!(rig.sent(), sent, "remembered");

    // "Refresh cover" forgets what they said too.
    assert!(service.known_missing().release_group_cover(GROUP));
    let refreshed = service
        .refresh_album_cover(RefreshCoverTarget {
            release_group_mbid: Some(GROUP.to_owned()),
            ..RefreshCoverTarget::default()
        })
        .await
        .expect("refresh runs");
    assert_eq!(refreshed.outcome, CoverRefreshOutcome::Missing);
    assert!(!service.known_missing().release_group_cover(GROUP));
    assert!(matches!(shown(&service).await, CoverLookup::Missing));
    assert_eq!(rig.asked(sent).len(), 1, "Deezer is asked again");

    rig.discogs_hits(&[(5, "The Herd - Paradise Lost")]);
    rig.discogs_release(5, &["Sad"], DISCOGS_PICTURE);
    let service = rig.service(with_token("t"));
    assert!(
        matches!(shown(&service).await, CoverLookup::Found(cover) if cover.source == "discogs")
    );
}

/// Without a token Discogs is never sent anything. A token it refuses rests
/// it, for every album, for an hour, and leaves no "no cover" behind; a new
/// token is tried at once.
#[tokio::test]
async fn discogs_needs_a_token_it_accepts() {
    let rig = Rig::new(herd_album()).await;
    rig.deezer_hits(&[]);
    let no_token = rig.service(AdvancedSettings::default());
    assert_eq!(embedded_source(&no_token).await, None);
    assert!(rig.asked(0).iter().all(|url| !url.contains("discogs")));

    let search = format!("{DISCOGS}/database/search");
    rig.json(
        &search,
        401,
        &json!({ "message": "You must authenticate to access this resource." }),
    );
    let refused = rig.service(with_token("old"));
    let to_discogs = || {
        rig.wire
            .sent()
            .into_iter()
            .filter(|sent| sent.url.as_str().starts_with(DISCOGS))
            .map(|sent| {
                sent.headers
                    .into_iter()
                    .find(|(name, _)| name == "authorization")
                    .map(|(_, value)| value)
            })
            .collect::<Vec<_>>()
    };
    for _ in 0..2 {
        assert_eq!(embedded_source(&refused).await, None);
    }
    assert!(matches!(shown(&refused).await, CoverLookup::Missing));
    assert_eq!(to_discogs(), vec![Some("Discogs token=old".to_owned())]);
    for kind in [
        format!("release:{RELEASE}"),
        format!("release-group:{GROUP}"),
    ] {
        assert_eq!(rig.cache().key(&format!("discogs:{kind}")).await, None);
    }

    rig.clock
        .advance(i64::try_from((REFUSED_TTL_SECS + 1) * 1000).unwrap());
    assert_eq!(embedded_source(&refused).await, None);
    assert_eq!(to_discogs().len(), 2, "asked again after the hour");

    // The next token works.
    rig.discogs_hits(&[(5, "The Herd - Paradise Lost")]);
    rig.discogs_release(5, &["Sad"], DISCOGS_PICTURE);
    // The scripted wire repeats its last answer: pass the queued refusal.
    let _ = rig
        .providers
        .discogs
        .search_releases("x", 1, 0.0, "x", RequestPriority::BackgroundSync)
        .await;
    let saved = rig.service(with_token("new"));
    assert_eq!(embedded_source(&saved).await.as_deref(), Some("discogs"));
    assert_eq!(
        to_discogs().last(),
        Some(&Some("Discogs token=new".to_owned()))
    );
}
