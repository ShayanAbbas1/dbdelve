//! The street map's pictures: one cache for the whole app, held in memory
//! and on disk, fed from the OpenStreetMap tile server only once the user has
//! said it may be.
//!
//! The server's usage policy sets the shape of this: a request names the app
//! in its User-Agent, no more than two are in flight, only tiles the pane is
//! showing are asked for, and what comes back is kept for days rather than
//! asked for again.

use std::{
    collections::{HashMap, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use gpui::{
    App, AppContext, Context, Entity, EventEmitter, Global, Image, ImageFormat, RenderImage,
};

use super::Tile;
use crate::{channel, store, update, workspace::spawn_blocking};

/// Whether the user has let DBDelve fetch the street map. Nothing leaves the
/// machine until this is `Allowed`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MapTiles {
    /// Not yet answered: the map offers the question.
    #[default]
    Unasked,
    Allowed,
    /// Said no. The map stops asking, and Settings can say yes later.
    Declined,
}

impl MapTiles {
    const ALL: [Self; 3] = [Self::Unasked, Self::Allowed, Self::Declined];

    pub fn slug(self) -> &'static str {
        match self {
            Self::Unasked => "unasked",
            Self::Allowed => "allowed",
            Self::Declined => "declined",
        }
    }

    /// Absent or unknown is `Unasked`: a file this build cannot read must
    /// never read as consent.
    pub fn from_slug(slug: Option<&str>) -> Self {
        Self::ALL
            .into_iter()
            .find(|choice| Some(choice.slug()) == slug)
            .unwrap_or_default()
    }
}

/// How long a tile on disk is used without asking the server again.
const FRESH_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// How long a tile that failed stays missing before the map asks again.
const RETRY_AFTER: Duration = Duration::from_secs(5 * 60);
/// The tile server's policy allows two connections at a time.
const MAX_IN_FLIGHT: usize = 2;
/// Decoded tiles held; a tile is a quarter of a megabyte.
const MEMORY_TILES: usize = 96;
const MAX_TILE_BYTES: u64 = 1 << 20;

enum Entry {
    /// Asked for: on disk, in line for the server, or on its way.
    Pending,
    Ready {
        image: Arc<RenderImage>,
        used: u64,
    },
    Failed(Instant),
}

/// The two-at-a-time rule and the line behind it, apart from any window or
/// socket so it can be tested.
#[derive(Default)]
struct Dispatch {
    waiting: VecDeque<Tile>,
    in_flight: usize,
}

impl Dispatch {
    fn enqueue(&mut self, tile: Tile) {
        if !self.waiting.contains(&tile) {
            self.waiting.push_back(tile);
        }
    }

    /// Forget the waiting tiles that are no longer wanted, and say which.
    fn drop_unwanted(&mut self, wanted: &[Tile]) -> Vec<Tile> {
        let (keep, dropped) = std::mem::take(&mut self.waiting)
            .into_iter()
            .partition(|tile| wanted.contains(tile));
        self.waiting = keep;
        dropped.into()
    }

    /// The next tile to fetch, if fewer than the limit are on their way.
    fn next(&mut self) -> Option<Tile> {
        if self.in_flight >= MAX_IN_FLIGHT {
            return None;
        }
        let tile = self.waiting.pop_front()?;
        self.in_flight += 1;
        Some(tile)
    }

    fn finished(&mut self) {
        self.in_flight = self.in_flight.saturating_sub(1);
    }
}

/// The user answered whether tiles may load, from a map or from Settings.
/// The workspace saves it.
pub struct Answered;

pub struct Tiles {
    consent: MapTiles,
    entries: HashMap<Tile, Entry>,
    dispatch: Dispatch,
    clock: u64,
    agent: ureq::Agent,
    directory: Option<PathBuf>,
}

impl EventEmitter<Answered> for Tiles {}

struct Shared(Entity<Tiles>);

impl Global for Shared {}

/// The app's one tile cache, made on first use.
pub fn shared(cx: &mut App) -> Entity<Tiles> {
    if let Some(Shared(tiles)) = cx.try_global::<Shared>() {
        return tiles.clone();
    }
    let tiles = cx.new(|_| Tiles::new());
    cx.set_global(Shared(tiles.clone()));
    tiles
}

impl Tiles {
    fn new() -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(10)))
            .user_agent(format!(
                "{} (+https://github.com/{})",
                channel::user_agent(),
                update::REPOSITORY
            ))
            .build()
            .into();
        Self {
            consent: MapTiles::Unasked,
            entries: HashMap::new(),
            dispatch: Dispatch::default(),
            clock: 0,
            agent,
            directory: store::tile_directory().ok(),
        }
    }

    pub fn consent(&self) -> MapTiles {
        self.consent
    }

    /// The answer saved by an earlier run: not given now, so not saved again.
    pub fn restore(&mut self, consent: MapTiles) {
        self.consent = consent;
    }

    pub fn set_consent(&mut self, consent: MapTiles, cx: &mut Context<Self>) {
        if self.consent == consent {
            return;
        }
        self.consent = consent;
        if consent != MapTiles::Allowed {
            self.dispatch.waiting.clear();
            self.entries
                .retain(|_, entry| !matches!(entry, Entry::Pending));
        }
        cx.emit(Answered);
        cx.notify();
    }

    /// The picture for a tile, if it has arrived. Always `None` until allowed.
    pub fn image(&mut self, tile: Tile) -> Option<Arc<RenderImage>> {
        if self.consent != MapTiles::Allowed {
            return None;
        }
        self.clock += 1;
        match self.entries.get_mut(&tile)? {
            Entry::Ready { image, used } => {
                *used = self.clock;
                Some(image.clone())
            }
            Entry::Pending | Entry::Failed(_) => None,
        }
    }

    /// Ask for what a pane is showing, which is all that is ever asked for.
    /// What an earlier call queued and the pane has since moved off is let go.
    pub fn request(&mut self, wanted: &[Tile], cx: &mut Context<Self>) {
        if self.consent != MapTiles::Allowed {
            return;
        }
        for tile in self.dispatch.drop_unwanted(wanted) {
            self.entries.remove(&tile);
        }
        for &tile in wanted {
            let missing = match self.entries.get(&tile) {
                None => true,
                Some(Entry::Failed(at)) => at.elapsed() >= RETRY_AFTER,
                Some(Entry::Pending | Entry::Ready { .. }) => false,
            };
            if missing {
                self.entries.insert(tile, Entry::Pending);
                self.look_on_disk(tile, cx);
            }
        }
    }

    fn path(&self, tile: Tile) -> Option<PathBuf> {
        Some(cache_path(self.directory.as_deref()?, tile))
    }

    fn look_on_disk(&mut self, tile: Tile, cx: &mut Context<Self>) {
        let Some(path) = self.path(tile) else {
            self.dispatch.enqueue(tile);
            self.pump(cx);
            return;
        };
        cx.spawn(async move |tiles, cx| {
            let found = spawn_blocking(cx.background_executor(), move || read_fresh(&path)).await;
            _ = tiles.update(cx, |tiles, cx| match found {
                Some(bytes) => tiles.install(tile, bytes, cx),
                // Dropped while the disk was read: it is not wanted any more.
                None if !matches!(tiles.entries.get(&tile), Some(Entry::Pending)) => {}
                None => {
                    tiles.dispatch.enqueue(tile);
                    tiles.pump(cx);
                }
            });
        })
        .detach();
    }

    fn pump(&mut self, cx: &mut Context<Self>) {
        while let Some(tile) = self.dispatch.next() {
            let agent = self.agent.clone();
            let path = self.path(tile);
            cx.spawn(async move |tiles, cx| {
                let fetched = spawn_blocking(cx.background_executor(), move || {
                    fetch(&agent, tile, path.as_deref())
                })
                .await;
                _ = tiles.update(cx, |tiles, cx| {
                    tiles.dispatch.finished();
                    match fetched {
                        Ok(bytes) => tiles.install(tile, bytes, cx),
                        Err(error) => {
                            // No tile coordinates: they say where the user looked.
                            tracing::debug!("a map tile could not be fetched: {error}");
                            tiles.entries.insert(tile, Entry::Failed(Instant::now()));
                            cx.notify();
                        }
                    }
                    tiles.pump(cx);
                });
            })
            .detach();
        }
    }

    fn install(&mut self, tile: Tile, bytes: Vec<u8>, cx: &mut Context<Self>) {
        let decoded = Image::from_bytes(ImageFormat::Png, bytes).to_image_data(cx.svg_renderer());
        let entry = match decoded {
            Ok(image) => {
                self.clock += 1;
                Entry::Ready {
                    image,
                    used: self.clock,
                }
            }
            Err(error) => {
                tracing::debug!("a map tile could not be decoded: {error}");
                Entry::Failed(Instant::now())
            }
        };
        self.entries.insert(tile, entry);
        self.evict(cx);
        cx.notify();
    }

    fn evict(&mut self, cx: &mut Context<Self>) {
        while self
            .entries
            .values()
            .filter(|entry| matches!(entry, Entry::Ready { .. }))
            .count()
            > MEMORY_TILES
        {
            let oldest = self
                .entries
                .iter()
                .filter_map(|(tile, entry)| match entry {
                    Entry::Ready { used, .. } => Some((*used, *tile)),
                    _ => None,
                })
                .min_by_key(|(used, _)| *used);
            let Some((_, tile)) = oldest else { return };
            if let Some(Entry::Ready { image, .. }) = self.entries.remove(&tile) {
                cx.drop_image(image, None);
            }
        }
    }
}

fn url(tile: Tile) -> String {
    format!(
        "https://tile.openstreetmap.org/{}/{}/{}.png",
        tile.z, tile.x, tile.y
    )
}

fn cache_path(directory: &Path, tile: Tile) -> PathBuf {
    directory
        .join(tile.z.to_string())
        .join(tile.x.to_string())
        .join(format!("{}.png", tile.y))
}

fn is_png(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
}

fn is_fresh(modified: SystemTime, now: SystemTime) -> bool {
    // A file from the future is as young as it gets.
    now.duration_since(modified)
        .map_or(true, |age| age < FRESH_FOR)
}

fn read_fresh(path: &Path) -> Option<Vec<u8>> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    if !is_fresh(modified, SystemTime::now()) {
        return None;
    }
    fs::read(path).ok().filter(|bytes| is_png(bytes))
}

/// Blocking. The server's tile, kept on disk; or, with the server out of
/// reach, whatever stale copy the disk has, which beats a hole in the map.
fn fetch(agent: &ureq::Agent, tile: Tile, path: Option<&Path>) -> Result<Vec<u8>, String> {
    let fetched = agent
        .get(&url(tile))
        .call()
        .map_err(|error| error.to_string())
        .and_then(|mut response| {
            response
                .body_mut()
                .with_config()
                .limit(MAX_TILE_BYTES)
                .read_to_vec()
                .map_err(|error| error.to_string())
        })
        .and_then(|bytes| match is_png(&bytes) {
            true => Ok(bytes),
            false => Err("the server answered with something other than a PNG".to_string()),
        });
    match fetched {
        Ok(bytes) => {
            if let Some(path) = path {
                keep(path, &bytes);
            }
            Ok(bytes)
        }
        Err(error) => path
            .and_then(|path| fs::read(path).ok())
            .filter(|bytes| is_png(bytes))
            .ok_or(error),
    }
}

/// Written beside and renamed over, so a read never sees half a tile.
fn keep(path: &Path, bytes: &[u8]) {
    let written = path
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| {
            let partial = path.with_extension("partial");
            fs::write(&partial, bytes)?;
            fs::rename(&partial, path)
        });
    if let Err(error) = written {
        tracing::debug!("a map tile could not be cached: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tile(x: u32) -> Tile {
        Tile { z: 5, x, y: 7 }
    }

    #[test]
    fn at_most_two_fetches_are_in_flight_and_the_next_waits_for_one_to_finish() {
        let mut dispatch = Dispatch::default();
        for x in 0..5 {
            dispatch.enqueue(tile(x));
        }
        assert_eq!(dispatch.next(), Some(tile(0)));
        assert_eq!(dispatch.next(), Some(tile(1)));
        assert_eq!(dispatch.next(), None);
        dispatch.finished();
        assert_eq!(dispatch.next(), Some(tile(2)));
        assert_eq!(dispatch.next(), None);
    }

    #[test]
    fn a_tile_asked_for_twice_is_fetched_once() {
        let mut dispatch = Dispatch::default();
        dispatch.enqueue(tile(1));
        dispatch.enqueue(tile(1));
        assert_eq!(dispatch.next(), Some(tile(1)));
        assert_eq!(dispatch.next(), None);
    }

    #[test]
    fn tiles_the_pane_moved_off_are_not_fetched() {
        let mut dispatch = Dispatch::default();
        for x in 0..4 {
            dispatch.enqueue(tile(x));
        }
        assert_eq!(
            dispatch.drop_unwanted(&[tile(2), tile(3)]),
            [tile(0), tile(1)]
        );
        assert_eq!(dispatch.next(), Some(tile(2)));
        assert_eq!(dispatch.next(), Some(tile(3)));
    }

    #[test]
    fn a_tile_is_addressed_as_the_server_and_the_cache_spell_it() {
        let at = Tile { z: 3, x: 4, y: 2 };
        assert_eq!(url(at), "https://tile.openstreetmap.org/3/4/2.png");
        assert_eq!(
            cache_path(Path::new("/cache"), at),
            Path::new("/cache/3/4/2.png")
        );
    }

    #[test]
    fn a_tile_is_fresh_for_a_week() {
        let now = SystemTime::now();
        assert!(is_fresh(now - Duration::from_secs(6 * 24 * 3600), now));
        assert!(!is_fresh(now - Duration::from_secs(8 * 24 * 3600), now));
        assert!(is_fresh(now + Duration::from_secs(60), now));
    }

    #[test]
    fn only_a_png_is_taken_for_a_tile() {
        assert!(is_png(b"\x89PNG\r\n\x1a\nrest"));
        assert!(!is_png(b"<html>rate limited</html>"));
    }

    #[test]
    fn nothing_but_a_plain_yes_reads_as_consent() {
        for choice in MapTiles::ALL {
            assert_eq!(MapTiles::from_slug(Some(choice.slug())), choice);
        }
        assert_eq!(MapTiles::from_slug(None), MapTiles::Unasked);
        assert_eq!(MapTiles::from_slug(Some("yes")), MapTiles::Unasked);
        assert_eq!(MapTiles::from_slug(Some("ALLOWED")), MapTiles::Unasked);
    }
}
