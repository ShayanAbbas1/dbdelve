//! The street map's pictures: one cache for the whole app, held in memory
//! and on disk, fed from the OpenStreetMap tile server only once the user has
//! said it may be.
//!
//! The server's usage policy sets the shape of this: a request names the app
//! in its User-Agent, no more than two are in flight, only tiles the pane is
//! showing are asked for, and what comes back is kept for days rather than
//! asked for again.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use gpui::{
    App, AppContext, Context, Entity, EntityId, EventEmitter, Global, Image, ImageFormat,
    RenderImage,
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
// ponytail: a week by the file's age, whatever the server's Cache-Control
// says, with no conditional request, and the directory is never pruned, so it
// grows with every area looked at. Keeping each tile's ETag beside it to
// revalidate, and trimming the oldest files past a size cap, is the upgrade.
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
    /// What each map on screen is showing, by the map's entity.
    wanted: HashMap<EntityId, Wants>,
    waiting: VecDeque<Tile>,
    in_flight: Vec<Tile>,
}

struct Wants {
    tiles: Vec<Tile>,
    /// Asked since the cache last told the maps to draw again. A map that
    /// stopped painting (its field filtered out, a staged edit over it, the
    /// panel showing JSON) never asks again, and nothing only it wants starts.
    painting: bool,
}

impl Dispatch {
    /// What the map `requester` shows now. Says which waiting tiles no map
    /// shows any more, which are let go.
    fn want(&mut self, requester: EntityId, tiles: Vec<Tile>) -> Vec<Tile> {
        let painting = true;
        self.wanted.insert(requester, Wants { tiles, painting });
        self.drop_unwanted()
    }

    /// The maps are about to draw again; until each asks, it is not painting.
    fn repaint(&mut self) {
        for wants in self.wanted.values_mut() {
            wants.painting = false;
        }
    }

    /// A map is gone. Says which waiting tiles only it showed.
    fn release(&mut self, requester: EntityId) -> Vec<Tile> {
        self.wanted.remove(&requester);
        self.drop_unwanted()
    }

    fn is_wanted(&self, tile: Tile) -> bool {
        self.wanted
            .values()
            .any(|wants| wants.tiles.contains(&tile))
    }

    fn drop_unwanted(&mut self) -> Vec<Tile> {
        let (keep, dropped) = std::mem::take(&mut self.waiting)
            .into_iter()
            .partition(|tile| self.is_wanted(*tile));
        self.waiting = keep;
        dropped.into()
    }

    fn enqueue(&mut self, tile: Tile) {
        if !self.waiting.contains(&tile) && !self.in_flight.contains(&tile) {
            self.waiting.push_back(tile);
        }
    }

    /// The next tile a painting map wants, if fewer than the limit are on
    /// their way.
    fn next(&mut self) -> Option<Tile> {
        if self.in_flight.len() >= MAX_IN_FLIGHT {
            return None;
        }
        let at = self.waiting.iter().position(|tile| {
            self.wanted
                .values()
                .any(|wants| wants.painting && wants.tiles.contains(tile))
        })?;
        let tile = self.waiting.remove(at)?;
        self.in_flight.push(tile);
        Some(tile)
    }

    fn finished(&mut self, tile: Tile) {
        self.in_flight.retain(|flying| *flying != tile);
    }

    /// Which of the decoded tiles, with when each was last used, to let go so
    /// no more than `MEMORY_TILES` are held, oldest first. A tile a map shows
    /// is never one: dropping it would only read it back for the next frame,
    /// so while the maps show more than that, all they show is held.
    fn evict(&self, ready: Vec<(u64, Tile)>) -> Vec<Tile> {
        let Some(excess) = ready.len().checked_sub(MEMORY_TILES) else {
            return Vec::new();
        };
        let shown: HashSet<Tile> = self
            .wanted
            .values()
            .flat_map(|wants| &wants.tiles)
            .copied()
            .collect();
        let mut spare: Vec<_> = ready
            .into_iter()
            .filter(|(_, tile)| !shown.contains(tile))
            .collect();
        spare.sort_unstable_by_key(|(used, _)| *used);
        spare
            .into_iter()
            .take(excess)
            .map(|(_, tile)| tile)
            .collect()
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
            self.dispatch = Dispatch {
                in_flight: std::mem::take(&mut self.dispatch.in_flight),
                ..Dispatch::default()
            };
            self.entries
                .retain(|_, entry| !matches!(entry, Entry::Pending));
        }
        cx.emit(Answered);
        cx.notify();
    }

    /// The picture for a tile, if it has arrived. Always `None` until allowed.
    pub fn image(&self, tile: Tile) -> Option<Arc<RenderImage>> {
        if self.consent != MapTiles::Allowed {
            return None;
        }
        match self.entries.get(&tile)? {
            Entry::Ready { image, .. } => Some(image.clone()),
            Entry::Pending | Entry::Failed(_) => None,
        }
    }

    /// Ask for what the map `requester` is showing, which is all that is ever
    /// asked for. What it queued before and no map shows now is let go.
    pub fn request(&mut self, requester: EntityId, wanted: Vec<Tile>, cx: &mut Context<Self>) {
        if self.consent != MapTiles::Allowed {
            return;
        }
        for tile in self.dispatch.want(requester, wanted.clone()) {
            self.entries.remove(&tile);
        }
        self.clock += 1;
        for tile in wanted {
            let missing = match self.entries.get_mut(&tile) {
                None => true,
                Some(Entry::Failed(at)) => at.elapsed() >= RETRY_AFTER,
                Some(Entry::Ready { used, .. }) => {
                    *used = self.clock;
                    false
                }
                Some(Entry::Pending) => false,
            };
            if missing {
                self.entries.insert(tile, Entry::Pending);
                self.look_on_disk(tile, cx);
            }
        }
        self.pump(cx);
    }

    /// Forget a map that is gone, and what only it wanted.
    pub fn release(&mut self, requester: EntityId) {
        for tile in self.dispatch.release(requester) {
            self.entries.remove(&tile);
        }
    }

    fn path(&self, tile: Tile) -> Option<PathBuf> {
        Some(cache_path(self.directory.as_deref()?, tile))
    }

    fn look_on_disk(&mut self, tile: Tile, cx: &mut Context<Self>) {
        let Some(path) = self.path(tile) else {
            self.dispatch.enqueue(tile);
            return;
        };
        cx.spawn(async move |tiles, cx| {
            let found = spawn_blocking(cx.background_executor(), {
                let path = path.clone();
                move || read_fresh(&path)
            })
            .await;
            _ = tiles.update(cx, |tiles, cx| {
                if let Some(bytes) = found {
                    if tiles.install(tile, bytes, cx) {
                        return;
                    }
                    // Cut short by a crash or a full disk: the server's copy
                    // replaces it.
                    _ = fs::remove_file(&path);
                }
                match (tiles.entries.get(&tile), tiles.dispatch.is_wanted(tile)) {
                    (Some(Entry::Pending), true) => {
                        tiles.dispatch.enqueue(tile);
                        tiles.ask_again(cx);
                    }
                    // Every map moved off it while the disk was read.
                    (Some(Entry::Pending), false) => {
                        tiles.entries.remove(&tile);
                    }
                    // Consent withdrawn while the disk was read.
                    _ => {}
                }
            });
        })
        .detach();
    }

    /// Fetching goes on only from `request`, which a map calls on every frame
    /// it paints: so the next tile waits for the maps to draw again, and one
    /// that no longer draws is not fetched for.
    fn ask_again(&mut self, cx: &mut Context<Self>) {
        self.dispatch.repaint();
        cx.notify();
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
                    tiles.dispatch.finished(tile);
                    let installed = match fetched {
                        Ok(bytes) => tiles.install(tile, bytes, cx),
                        Err(error) => {
                            // No tile coordinates: they say where the user looked.
                            tracing::debug!("a map tile could not be fetched: {error}");
                            false
                        }
                    };
                    if !installed {
                        tiles.entries.insert(tile, Entry::Failed(Instant::now()));
                    }
                    tiles.ask_again(cx);
                });
            })
            .detach();
        }
    }

    /// Decode a tile and keep it. False when the bytes are no picture.
    fn install(&mut self, tile: Tile, bytes: Vec<u8>, cx: &mut Context<Self>) -> bool {
        let image =
            match Image::from_bytes(ImageFormat::Png, bytes).to_image_data(cx.svg_renderer()) {
                Ok(image) => image,
                Err(error) => {
                    tracing::debug!("a map tile could not be decoded: {error}");
                    return false;
                }
            };
        self.clock += 1;
        self.entries.insert(
            tile,
            Entry::Ready {
                image,
                used: self.clock,
            },
        );
        self.evict(cx);
        cx.notify();
        true
    }

    fn evict(&mut self, cx: &mut Context<Self>) {
        let ready: Vec<(u64, Tile)> = self
            .entries
            .iter()
            .filter_map(|(tile, entry)| match entry {
                Entry::Ready { used, .. } => Some((*used, *tile)),
                Entry::Pending | Entry::Failed(_) => None,
            })
            .collect();
        for tile in self.dispatch.evict(ready) {
            if let Some(Entry::Ready { image, .. }) = self.entries.remove(&tile) {
                cx.drop_image(image, None);
            }
        }
    }
}

#[cfg(test)]
impl Tiles {
    pub fn hold(&mut self, requester: EntityId, tiles: Vec<Tile>) {
        self.dispatch.want(requester, tiles);
    }

    /// Whether a map shows `tile`, which keeps it from eviction.
    pub fn is_shown(&self, tile: Tile) -> bool {
        self.dispatch.is_wanted(tile)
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
    // No test build ever reaches the tile server, whatever a test lays out.
    let fetched = if cfg!(test) {
        Err("tests do not fetch tiles".to_string())
    } else {
        agent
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
            })
    };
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
        dispatch.want(EntityId::from(1), (0..5).map(tile).collect());
        for x in 0..5 {
            dispatch.enqueue(tile(x));
        }
        assert_eq!(dispatch.next(), Some(tile(0)));
        assert_eq!(dispatch.next(), Some(tile(1)));
        assert_eq!(dispatch.next(), None);
        dispatch.finished(tile(0));
        assert_eq!(dispatch.next(), Some(tile(2)));
        assert_eq!(dispatch.next(), None);
    }

    #[test]
    fn a_tile_on_its_way_is_not_asked_for_again() {
        let mut dispatch = Dispatch::default();
        dispatch.want(EntityId::from(1), vec![tile(1)]);
        dispatch.enqueue(tile(1));
        assert_eq!(dispatch.next(), Some(tile(1)));
        dispatch.enqueue(tile(1));
        assert_eq!(dispatch.next(), None);
    }

    #[test]
    fn two_maps_keep_each_other_s_tiles_and_only_what_none_shows_is_dropped() {
        let (shape, geo) = (EntityId::from(1), EntityId::from(2));
        let mut dispatch = Dispatch::default();
        assert_eq!(dispatch.want(shape, vec![tile(0), tile(1)]), []);
        assert_eq!(dispatch.want(geo, vec![tile(2)]), []);
        for x in 0..3 {
            dispatch.enqueue(tile(x));
        }
        // Each map asks every frame; neither cancels the other's.
        assert_eq!(dispatch.want(shape, vec![tile(0), tile(1)]), []);
        assert_eq!(dispatch.want(geo, vec![tile(2)]), []);

        assert_eq!(dispatch.want(shape, vec![tile(1)]), [tile(0)]);
        assert_eq!(dispatch.release(geo), [tile(2)]);
        assert!(!dispatch.is_wanted(tile(2)));
        assert_eq!(dispatch.next(), Some(tile(1)));
        assert_eq!(dispatch.next(), None);
    }

    #[test]
    fn a_map_that_stopped_painting_has_nothing_more_fetched_for_it() {
        let (hidden, shown) = (EntityId::from(1), EntityId::from(2));
        let mut dispatch = Dispatch::default();
        dispatch.want(hidden, vec![tile(0), tile(1), tile(2)]);
        dispatch.want(shown, vec![tile(3)]);
        for x in 0..4 {
            dispatch.enqueue(tile(x));
        }
        assert_eq!(dispatch.next(), Some(tile(0)));
        assert_eq!(dispatch.next(), Some(tile(1)));

        // Tile 0 lands and the maps draw again; only `shown` still paints.
        dispatch.finished(tile(0));
        dispatch.repaint();
        assert_eq!(dispatch.next(), None, "nothing until a map asks");
        dispatch.want(shown, vec![tile(3)]);
        assert_eq!(dispatch.next(), Some(tile(3)));
        dispatch.finished(tile(1));
        assert_eq!(dispatch.next(), None, "tile 2 waits for its map to paint");

        dispatch.want(hidden, vec![tile(0), tile(1), tile(2)]);
        assert_eq!(dispatch.next(), Some(tile(2)));
    }

    #[test]
    fn a_tile_a_map_shows_is_never_evicted_however_many_are_held() {
        let map = EntityId::from(1);
        let mut dispatch = Dispatch::default();
        let held = MEMORY_TILES as u32 + 12;
        // The maps show more than the cache holds, and the oldest of them.
        dispatch.want(map, (0..MEMORY_TILES as u32 + 6).map(tile).collect());
        let ready = (0..held).map(|x| (u64::from(x), tile(x))).collect();
        let evicted = dispatch.evict(ready);
        assert_eq!(
            evicted,
            (MEMORY_TILES as u32 + 6..held)
                .map(tile)
                .collect::<Vec<_>>()
        );

        dispatch.release(map);
        let ready = (0..held).map(|x| (u64::from(x), tile(x))).collect();
        assert_eq!(dispatch.evict(ready), (0..12).map(tile).collect::<Vec<_>>());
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
