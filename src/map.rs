//! The map's model side: shapes, how coordinates become world units, which
//! part of the world a viewport shows, and which tiles and grid lines lie
//! under it. Nothing here touches gpui, so all of it is tested without a
//! window. `map_view` paints what this computes and `map::tiles` fetches the
//! pictures.

pub mod tiles;

/// How deep a value's parentheses may nest. Real geometry stops at three, a
/// multipolygon's; the wkt crate recurses once a level with no limit of its
/// own, so a hostile value much deeper would take the stack with it.
const MAX_NESTING: usize = 32;
/// Screen points closer than this to the last kept are one point to the eye.
const MIN_POINT_GAP: f64 = 0.75;

/// A value as the map reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct Geometry {
    /// From a leading `SRID=n;`, as PostGIS's `ST_AsEWKT` writes it.
    pub srid: Option<u32>,
    pub shapes: Vec<Shape>,
}

/// The pieces a geometry draws as, or `None` for text that is not a geometry
/// this map can draw (a curve type, a typo, a clipped value). An empty
/// geometry draws as nothing, which is no pieces. Z and M are dropped: the
/// map is flat.
pub fn parse(text: &str) -> Option<Geometry> {
    let (srid, text) = match text.strip_prefix("SRID=") {
        Some(tagged) => {
            let (srid, text) = tagged.split_once(';')?;
            (Some(srid.parse().ok()?), text)
        }
        None => (None, text),
    };
    let deepest = text
        .bytes()
        .scan(0usize, |depth, byte| {
            match byte {
                b'(' => *depth += 1,
                b')' => *depth = depth.saturating_sub(1),
                _ => {}
            }
            Some(*depth)
        })
        .max();
    if deepest > Some(MAX_NESTING) {
        return None;
    }
    let mut shapes = Vec::new();
    flatten(text.parse().ok()?, &mut shapes);
    shapes.retain(|shape| shape.coords().next().is_some());
    let finite = shapes
        .iter()
        .flat_map(Shape::coords)
        .all(|at| at.x.is_finite() && at.y.is_finite());
    finite.then_some(Geometry { srid, shapes })
}

fn flatten(geometry: wkt::Wkt<f64>, out: &mut Vec<Shape>) {
    use wkt::{
        Wkt,
        types::{Coord, LineString, Point, Polygon},
    };
    let point = |point: &Point<f64>| point.coord().map(|at| Shape::Point(Vec2::new(at.x, at.y)));
    let line = |line: &LineString<f64>| {
        line.coords()
            .iter()
            .map(|at: &Coord<f64>| Vec2::new(at.x, at.y))
            .collect::<Vec<_>>()
    };
    let polygon =
        |polygon: &Polygon<f64>| Shape::Polygon(polygon.rings().iter().map(line).collect());
    match geometry {
        Wkt::Point(one) => out.extend(point(&one)),
        Wkt::LineString(one) => out.push(Shape::Line(line(&one))),
        Wkt::Polygon(one) => out.push(polygon(&one)),
        Wkt::MultiPoint(many) => out.extend(many.points().iter().filter_map(point)),
        Wkt::MultiLineString(many) => {
            out.extend(many.line_strings().iter().map(|one| Shape::Line(line(one))))
        }
        Wkt::MultiPolygon(many) => out.extend(many.polygons().iter().map(polygon)),
        Wkt::GeometryCollection(many) => {
            for member in many.into_inner().0 {
                flatten(member, out);
            }
        }
    }
}

/// A pair of numbers: a coordinate as stored, a point in world units, or a
/// size or position in pixels. Which one is the caller's to say.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vec2 {
    pub x: f64,
    pub y: f64,
}

impl Vec2 {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// One drawable piece of a geometry. Multi-part types and collections are
/// flattened into these: the map draws pieces and never needs to know which
/// whole they came from.
#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    Point(Vec2),
    Line(Vec<Vec2>),
    /// The outer ring first, then its holes. Rings are closed by the data.
    Polygon(Vec<Vec<Vec2>>),
}

impl Shape {
    pub fn coords(&self) -> Box<dyn Iterator<Item = Vec2> + '_> {
        match self {
            Self::Point(at) => Box::new(std::iter::once(*at)),
            Self::Line(points) => Box::new(points.iter().copied()),
            Self::Polygon(rings) => Box::new(rings.iter().flatten().copied()),
        }
    }

    /// The shape as a view of `scale` pixels to the unit draws it: thinned
    /// to what the eye can tell apart, and drawn as a point at its middle
    /// where it spans under two gaps each way. A ring that small can thin to
    /// fewer than three points, which neither fill nor outline draws, and a
    /// value counted as drawn must be seen and picked somewhere.
    pub fn drawn(&self, scale: f64) -> Self {
        let gap = MIN_POINT_GAP / scale;
        if let Some(bounds) = Bounds::of(self.coords())
            && bounds.max.x - bounds.min.x < 2.0 * gap
            && bounds.max.y - bounds.min.y < 2.0 * gap
        {
            return Self::Point(bounds.centre());
        }
        match self {
            Self::Point(at) => Self::Point(*at),
            Self::Line(points) => Self::Line(thin(points, gap)),
            Self::Polygon(rings) => {
                Self::Polygon(rings.iter().map(|ring| thin(ring, gap)).collect())
            }
        }
    }

    fn projected(&self, crs: Crs) -> Self {
        let line = |points: &[Vec2]| points.iter().map(|at| crs.project(*at)).collect();
        match self {
            Self::Point(at) => Self::Point(crs.project(*at)),
            Self::Line(points) => Self::Line(line(points)),
            Self::Polygon(rings) => Self::Polygon(rings.iter().map(|ring| line(ring)).collect()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bounds {
    pub min: Vec2,
    pub max: Vec2,
}

impl Bounds {
    pub fn of(points: impl IntoIterator<Item = Vec2>) -> Option<Self> {
        points.into_iter().fold(None, |bounds, at| {
            Some(match bounds {
                None => Self { min: at, max: at },
                Some(b) => Self {
                    min: Vec2::new(b.min.x.min(at.x), b.min.y.min(at.y)),
                    max: Vec2::new(b.max.x.max(at.x), b.max.y.max(at.y)),
                },
            })
        })
    }

    fn reach(self) -> f64 {
        [self.min.x, self.min.y, self.max.x, self.max.y]
            .into_iter()
            .fold(0.0, |reach, at| reach.max(at.abs()))
    }

    fn centre(self) -> Vec2 {
        Vec2::new(
            (self.min.x + self.max.x) / 2.0,
            (self.min.y + self.max.y) / 2.0,
        )
    }

    pub fn contains(self, at: Vec2) -> bool {
        (self.min.x..=self.max.x).contains(&at.x) && (self.min.y..=self.max.y).contains(&at.y)
    }

    pub fn intersects(self, other: Self) -> bool {
        self.min.x <= other.max.x
            && other.min.x <= self.max.x
            && self.min.y <= other.max.y
            && other.min.y <= self.max.y
    }

    pub fn grown(self, by: f64) -> Self {
        Self {
            min: Vec2::new(self.min.x - by, self.min.y - by),
            max: Vec2::new(self.max.x + by, self.max.y + by),
        }
    }
}

/// What the numbers mean, which decides whether a street map can sit under
/// them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Crs {
    /// Degrees of longitude and latitude, drawn on Web Mercator.
    LonLat,
    /// Units of some projected system, drawn as they are.
    Planar,
}

/// How far in a view may be asked to go, as Web Mercator zoom levels: level
/// `z` makes the world `256 * 2^z` pixels across.
const TILE_SIZE: f64 = 256.0;
const MIN_ZOOM: f64 = -1.0;
/// The OSM tile server serves no deeper than this, so a view goes no deeper.
const MAX_ZOOM: u8 = 19;
/// Where a lone point is shown, zoom 14: a neighbourhood, not the whole planet.
const POINT_SCALE: f64 = TILE_SIZE * (1u32 << 14) as f64;

/// Latitudes past this do not exist on Web Mercator's square.
const MAX_LATITUDE: f64 = 85.051_128_779_806_59;

impl Crs {
    /// Geography and WGS 84 (4326 or Oracle 8307) use degrees. Any
    /// other SRID is a plane. With none (the Postgres render leaves 4326 off,
    /// and other engines write none), degrees is a guess that holds while
    /// every coordinate fits on the globe.
    // ponytail: other known SRIDs draw as a plane, so a geographic one
    // (4269, 4258) gets no street map, and 3857, which is the street map's own
    // projection, gets none either. Asking `spatial_ref_sys` which SRIDs are
    // geographic, and drawing 3857 straight onto the tiles, is the upgrade.
    pub fn detect(data_type: &str, geometry: &Geometry) -> Self {
        if data_type.eq_ignore_ascii_case("geography") {
            return Self::LonLat;
        }
        match geometry.srid {
            Some(4326) => return Self::LonLat,
            // 8307 belongs to Oracle's catalog, not the EPSG namespace.
            Some(8307) if data_type.eq_ignore_ascii_case("MDSYS.SDO_GEOMETRY") => {
                return Self::LonLat;
            }
            Some(srid) if srid != 0 => return Self::Planar,
            _ => {}
        }
        let on_globe = geometry
            .shapes
            .iter()
            .flat_map(Shape::coords)
            .all(|at| at.x.abs() <= 180.0 && at.y.abs() <= 90.0);
        if on_globe { Self::LonLat } else { Self::Planar }
    }

    /// A coordinate in world units: Web Mercator's unit square, north up, for
    /// degrees; the plane with y flipped to screen order otherwise.
    // ponytail: longitudes are projected as stored, so a shape across the
    // antimeridian (179 to -179) is fitted and drawn the long way round the
    // world. Unwrapping each shape's longitudes against its first before
    // projecting is the upgrade.
    pub fn project(self, at: Vec2) -> Vec2 {
        match self {
            Self::LonLat => {
                let lat = at.y.clamp(-MAX_LATITUDE, MAX_LATITUDE).to_radians();
                Vec2::new(
                    (at.x + 180.0) / 360.0,
                    0.5 - (std::f64::consts::FRAC_PI_4 + lat / 2.0).tan().ln()
                        / std::f64::consts::TAU,
                )
            }
            Self::Planar => Vec2::new(at.x, -at.y),
        }
    }

    pub fn has_tiles(self) -> bool {
        self == Self::LonLat
    }

    /// How far a view around the world point `around` may zoom. A plane's
    /// range is relative to how big its numbers are: a pixel finer than the
    /// coordinates can tell apart draws nothing new, and every grid step past
    /// that is lost to rounding.
    /// `reach` is the largest absolute world coordinate drawn: a plane's
    /// zoom stops where that coordinate would land past about 1e12 pixels,
    /// beyond which clipping it to the pane loses the crossing to rounding.
    fn scale_range(self, reach: f64) -> (f64, f64) {
        match self {
            Self::LonLat => (
                TILE_SIZE * MIN_ZOOM.exp2(),
                TILE_SIZE * f64::from(MAX_ZOOM).exp2(),
            ),
            Self::Planar => {
                let reach = reach.max(1.0);
                (1e-9 / reach, 1e12 / reach)
            }
        }
    }
}

/// One row's value, in world units.
#[derive(Clone, Debug, PartialEq)]
pub struct Feature {
    pub row: usize,
    pub shapes: Vec<Shape>,
    pub bounds: Bounds,
}

/// What one map draws: values, each with the row it came from, projected
/// into world units once rather than on every frame.
#[derive(Clone, Debug, PartialEq)]
pub struct Layer {
    pub crs: Crs,
    /// In row order, one per row with something to draw.
    pub features: Vec<Feature>,
    /// Of every feature together: what a fit shows.
    pub bounds: Option<Bounds>,
}

impl Layer {
    /// `values` are each row's shapes as stored, in `crs`, in row order.
    pub fn new(crs: Crs, values: impl IntoIterator<Item = (usize, Vec<Shape>)>) -> Self {
        let features: Vec<Feature> = values
            .into_iter()
            .filter_map(|(row, shapes)| {
                let shapes: Vec<Shape> = shapes.iter().map(|shape| shape.projected(crs)).collect();
                let bounds = Bounds::of(shapes.iter().flat_map(Shape::coords))?;
                Some(Feature {
                    row,
                    shapes,
                    bounds,
                })
            })
            .collect();
        let bounds = Bounds::of(
            features
                .iter()
                .flat_map(|feature| [feature.bounds.min, feature.bounds.max]),
        );
        Self {
            crs,
            features,
            bounds,
        }
    }

    /// The largest absolute world coordinate drawn, which bounds how far a
    /// plane may be zoomed.
    pub fn reach(&self) -> f64 {
        self.bounds.map_or(0.0, Bounds::reach)
    }

    /// Whether a view of this layer suits `other` as well: the same ground in
    /// the same CRS, as a layer of the same rows in another order has.
    pub fn same_ground(&self, other: &Layer) -> bool {
        self.crs == other.crs && self.bounds == other.bounds
    }

    /// The feature of `row`, if it draws.
    fn of_row(&self, row: usize) -> Option<usize> {
        self.features
            .binary_search_by_key(&row, |feature| feature.row)
            .ok()
    }

    /// The order features are drawn in, bottom first, by index: row order,
    /// with `on_top`'s row last so nothing covers it.
    pub fn drawing_order(&self, on_top: Option<usize>) -> impl DoubleEndedIterator<Item = usize> {
        let top = on_top.and_then(|row| self.of_row(row));
        (0..self.features.len())
            .filter(move |index| Some(*index) != top)
            .chain(top)
    }
}

/// Every row's value of one column as one layer: `cells` are each row's text
/// with its row, NULLs left out. What does not parse or has nothing to draw is
/// left out too, so the layer's features are what a count of drawn rows reads.
/// The column shares one map, so it is degrees only while every value on its
/// own would be.
// ponytail: values in several projected SRIDs are drawn on one plane as if
// their units were the same. Reprojecting needs `spatial_ref_sys` and a
// projection library; until then a column that mixes systems draws each in
// its own corner of the plane.
pub fn column_layer<'a>(
    data_type: &str,
    cells: impl IntoIterator<Item = (usize, &'a str)>,
) -> Layer {
    let parsed: Vec<(usize, Geometry)> = cells
        .into_iter()
        .filter_map(|(row, text)| Some((row, parse(text)?)))
        .filter(|(_, geometry)| !geometry.shapes.is_empty())
        .collect();
    let degrees = parsed
        .iter()
        .all(|(_, geometry)| Crs::detect(data_type, geometry) == Crs::LonLat);
    let crs = if degrees { Crs::LonLat } else { Crs::Planar };
    Layer::new(
        crs,
        parsed
            .into_iter()
            .map(|(row, geometry)| (row, geometry.shapes)),
    )
}

/// The row whose value lies under `at`, a pane position, by what is drawn on
/// top: every point over every line over every polygon, as `map_view` paints
/// them, and within a kind, later rows and then `on_top` over the rest. A
/// point or line is hit within `slop` pixels of it, a polygon wherever it is
/// filled or within `slop` of its edge, each as `Shape::drawn` draws it.
pub fn hit(
    layer: &Layer,
    view: Viewport,
    pane: Vec2,
    at: Vec2,
    slop: f64,
    on_top: Option<usize>,
) -> Option<usize> {
    let world = view.to_world(at, pane);
    let reach = slop / view.scale;
    let screen = |coord: &Vec2| view.to_screen(*coord, pane);
    let near_line = |points: &[Vec2]| {
        let points: Vec<Vec2> = points.iter().map(screen).collect();
        match points.as_slice() {
            [only] => distance(*only, at) <= slop,
            _ => points
                .windows(2)
                .any(|pair| segment_distance(pair[0], pair[1], at) <= slop),
        }
    };
    let candidates: Vec<(usize, Vec<Shape>)> = layer
        .drawing_order(on_top)
        .rev()
        .map(|index| &layer.features[index])
        .filter(|feature| feature.bounds.grown(reach).contains(world))
        .map(|feature| {
            let drawn = feature.shapes.iter().map(|shape| shape.drawn(view.scale));
            (feature.row, drawn.collect())
        })
        .collect();
    let kinds: [&dyn Fn(&Shape) -> bool; 3] = [
        &|shape| matches!(shape, Shape::Point(coord) if distance(screen(coord), at) <= slop),
        &|shape| matches!(shape, Shape::Line(points) if near_line(points)),
        &|shape| match shape {
            Shape::Polygon(rings) => {
                filled(rings, world) || rings.iter().any(|ring| near_line(ring))
            }
            _ => false,
        },
    ];
    kinds.iter().find_map(|hits| {
        candidates
            .iter()
            .find(|(_, shapes)| shapes.iter().any(hits))
            .map(|(row, _)| *row)
    })
}

fn distance(a: Vec2, b: Vec2) -> f64 {
    (a.x - b.x).hypot(a.y - b.y)
}

fn segment_distance(a: Vec2, b: Vec2, at: Vec2) -> f64 {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let length = dx * dx + dy * dy;
    let t = match length > 0.0 {
        true => (((at.x - a.x) * dx + (at.y - a.y) * dy) / length).clamp(0.0, 1.0),
        false => 0.0,
    };
    distance(lerp(a, b, t), at)
}

/// Whether `at` is filled by `rings` under the even-odd rule, the rule the
/// map fills with, so a hole is not part of its polygon.
pub fn filled(rings: &[Vec<Vec2>], at: Vec2) -> bool {
    let crossings = rings
        .iter()
        .flat_map(|ring| {
            let closing = ring.last().into_iter().chain(ring.iter());
            closing.zip(ring.iter())
        })
        .filter(|(a, b)| {
            (a.y > at.y) != (b.y > at.y) && at.x < a.x + (at.y - a.y) / (b.y - a.y) * (b.x - a.x)
        })
        .count();
    crossings % 2 == 1
}

/// Points thinned to what the eye can tell apart: none kept within `gap` of
/// the last kept, on either axis, and the last always kept. A country's
/// border has more vertices than the pane has pixels.
fn thin(points: &[Vec2], gap: f64) -> Vec<Vec2> {
    let mut kept: Vec<Vec2> = Vec::with_capacity(points.len().min(4096));
    for (index, here) in points.iter().enumerate() {
        let near = kept
            .last()
            .is_some_and(|prev| (here.x - prev.x).abs() < gap && (here.y - prev.y).abs() < gap);
        if !near || index + 1 == points.len() {
            kept.push(*here);
        }
    }
    kept
}

/// The part of the world in view: the world point at the middle of the pane
/// and how many pixels one world unit takes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub centre: Vec2,
    pub scale: f64,
}

impl Viewport {
    /// Everything in `layer` in a pane of `size`, with `margin` pixels clear
    /// on every side. A point, or shapes with no extent, get a fixed
    /// neighbourhood rather than an infinite zoom.
    pub fn fit(layer: &Layer, size: Vec2, margin: f64) -> Self {
        let crs = layer.crs;
        let Some(bounds) = layer.bounds else {
            return Self::world(crs, size);
        };
        let (min, max) = crs.scale_range(bounds.reach());
        let room = Vec2::new(
            (size.x - 2.0 * margin).max(1.0),
            (size.y - 2.0 * margin).max(1.0),
        );
        let extent = Vec2::new(bounds.max.x - bounds.min.x, bounds.max.y - bounds.min.y);
        let fill = |room: f64, extent: f64| match extent > 0.0 {
            true => room / extent,
            false => f64::INFINITY,
        };
        let wanted = fill(room.x, extent.x).min(fill(room.y, extent.y));
        let scale = match crs {
            // Zooming in past a street is no better a picture of one shape.
            Crs::LonLat => wanted.min(POINT_SCALE),
            Crs::Planar if wanted.is_finite() => wanted,
            Crs::Planar => 1.0,
        };
        Self {
            centre: bounds.centre(),
            scale: scale.clamp(min, max),
        }
    }

    /// The whole of what a crs can show, for a pane with nothing in it.
    fn world(crs: Crs, size: Vec2) -> Self {
        match crs {
            Crs::LonLat => Self {
                centre: Vec2::new(0.5, 0.5),
                scale: size.x.min(size.y).max(TILE_SIZE * MIN_ZOOM.exp2()),
            },
            Crs::Planar => Self {
                centre: Vec2::default(),
                scale: 1.0,
            },
        }
    }

    /// Where a world point lands in a pane of `size`, from its top left.
    pub fn to_screen(self, world: Vec2, size: Vec2) -> Vec2 {
        Vec2::new(
            (world.x - self.centre.x) * self.scale + size.x / 2.0,
            (world.y - self.centre.y) * self.scale + size.y / 2.0,
        )
    }

    pub fn to_world(self, screen: Vec2, size: Vec2) -> Vec2 {
        Vec2::new(
            (screen.x - size.x / 2.0) / self.scale + self.centre.x,
            (screen.y - size.y / 2.0) / self.scale + self.centre.y,
        )
    }

    pub fn pan(&mut self, delta: Vec2) {
        self.settle(Self {
            centre: Vec2::new(
                self.centre.x - delta.x / self.scale,
                self.centre.y - delta.y / self.scale,
            ),
            scale: self.scale,
        });
    }

    /// Zoom by `factor`, keeping the world point under `anchor` where it is.
    /// `reach` is what [`reach`] says of the shapes drawn.
    pub fn zoom_at(&mut self, crs: Crs, anchor: Vec2, size: Vec2, factor: f64, reach: f64) {
        let under = self.to_world(anchor, size);
        let (min, max) = crs.scale_range(reach.max(under.x.abs()).max(under.y.abs()));
        let scale = (self.scale * factor).clamp(min, max);
        self.settle(Self {
            centre: Vec2::new(
                under.x - (anchor.x - size.x / 2.0) / scale,
                under.y - (anchor.y - size.y / 2.0) / scale,
            ),
            scale,
        });
    }

    /// Takes `next` only if every number in it is one: at coordinates near
    /// f64's limits a pan or zoom can overflow, and a view that has gone
    /// infinite cannot be dragged back.
    fn settle(&mut self, next: Self) {
        let finite = [next.centre.x, next.centre.y, next.scale]
            .iter()
            .all(|at| at.is_finite());
        if finite && next.scale > 0.0 {
            *self = next;
        }
    }
}

/// One picture of the street map, by the tile server's own addressing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Tile {
    pub z: u8,
    pub x: u32,
    pub y: u32,
}

/// A tile and where it falls in the pane.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlacedTile {
    pub tile: Tile,
    pub origin: Vec2,
    pub size: f64,
}

/// The tiles that cover a pane, and no others. The level is the nearest to
/// the viewport's scale, so a tile is drawn at most a little larger or smaller
/// than it was made.
pub fn visible_tiles(viewport: Viewport, size: Vec2) -> Vec<PlacedTile> {
    let z = (viewport.scale / TILE_SIZE)
        .log2()
        .round()
        .clamp(0.0, f64::from(MAX_ZOOM)) as u8;
    let across = f64::from(1u32 << z);
    let tile_px = viewport.scale / across;

    let top_left = viewport.to_world(Vec2::default(), size);
    let bottom_right = viewport.to_world(size, size);
    let first_x = (top_left.x * across).floor() as i64;
    // An edge exactly on a tile's border belongs to the tile before it.
    let last_x = ((bottom_right.x * across).ceil() as i64 - 1).max(first_x);
    let first_y = ((top_left.y * across).floor() as i64).max(0);
    let last_y = ((bottom_right.y * across).ceil() as i64 - 1).min(across as i64 - 1);

    let mut placed = Vec::new();
    for x in first_x..=last_x {
        for y in first_y..=last_y {
            let origin = viewport.to_screen(Vec2::new(x as f64 / across, y as f64 / across), size);
            placed.push(PlacedTile {
                // The world repeats sideways; the server only knows one copy.
                tile: Tile {
                    z,
                    x: x.rem_euclid(across as i64) as u32,
                    y: y as u32,
                },
                origin,
                size: tile_px,
            });
        }
    }
    placed
}

/// How far past the pane's edges a shape is cut, in pixels: further than a
/// stroke or a point reaches, so the cut and the edge it leaves never show.
const CLIP_MARGIN: f64 = 16.0;

/// What of a pane of `size` a shape is cut to before it is drawn. Uncut, a
/// vertex deep off screen would reach the tessellator as a coordinate in the
/// millions, which it draws as garbage.
pub fn pane_clip(size: Vec2) -> Bounds {
    Bounds {
        min: Vec2::new(-CLIP_MARGIN, -CLIP_MARGIN),
        max: Vec2::new(size.x + CLIP_MARGIN, size.y + CLIP_MARGIN),
    }
}

/// The runs of a line that lie inside `clip`, each cut where it crosses the
/// edge, so what is drawn of a segment lies on the segment.
pub fn clip_line(points: &[Vec2], clip: Bounds) -> Vec<Vec<Vec2>> {
    let mut runs = Vec::new();
    let mut run: Vec<Vec2> = Vec::new();
    let mut end_run = |run: &mut Vec<Vec2>| {
        let ended = std::mem::take(run);
        if ended.len() >= 2 {
            runs.push(ended);
        }
    };
    for pair in points.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let Some((enter, leave)) = clip_segment(a, b, clip) else {
            end_run(&mut run);
            continue;
        };
        if enter > 0.0 {
            end_run(&mut run);
        }
        if run.is_empty() {
            run.push(lerp(a, b, enter));
        }
        run.push(lerp(a, b, leave));
        if leave < 1.0 {
            end_run(&mut run);
        }
    }
    end_run(&mut run);
    runs
}

/// Liang-Barsky: how far along `a` to `b` the segment enters and leaves
/// `clip`, or `None` where it misses it.
fn clip_segment(a: Vec2, b: Vec2, clip: Bounds) -> Option<(f64, f64)> {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let (mut enter, mut leave) = (0.0f64, 1.0f64);
    for (towards, room) in [
        (-dx, a.x - clip.min.x),
        (dx, clip.max.x - a.x),
        (-dy, a.y - clip.min.y),
        (dy, clip.max.y - a.y),
    ] {
        if towards == 0.0 {
            if room < 0.0 {
                return None;
            }
            continue;
        }
        let at = room / towards;
        if towards < 0.0 {
            enter = enter.max(at);
        } else {
            leave = leave.min(at);
        }
        if enter > leave {
            return None;
        }
    }
    Some((enter, leave))
}

/// Sutherland-Hodgman: a ring cut to `clip`, still one ring. Where it runs
/// off the pane it follows `clip`'s edge, which lies off screen, so a ring
/// larger than the pane still fills it and the rings of one polygon still
/// fill even-odd: a hole cut to the same edge cancels the outer ring there.
pub fn clip_ring(ring: &[Vec2], clip: Bounds) -> Vec<Vec2> {
    let mut ring = ring.to_vec();
    for (vertical, edge, keep_above) in [
        (true, clip.min.x, true),
        (true, clip.max.x, false),
        (false, clip.min.y, true),
        (false, clip.max.y, false),
    ] {
        let along = |at: Vec2| if vertical { at.x } else { at.y };
        let inside = |at: Vec2| (along(at) >= edge) == keep_above || along(at) == edge;
        let cross = |a: Vec2, b: Vec2| lerp(a, b, (edge - along(a)) / (along(b) - along(a)));
        let input = std::mem::take(&mut ring);
        let Some(&last) = input.last() else {
            break;
        };
        let mut previous = last;
        for &at in &input {
            match (inside(previous), inside(at)) {
                (true, true) => ring.push(at),
                (true, false) => ring.push(cross(previous, at)),
                (false, true) => ring.extend([cross(previous, at), at]),
                (false, false) => {}
            }
            previous = at;
        }
    }
    ring
}

fn lerp(a: Vec2, b: Vec2, t: f64) -> Vec2 {
    Vec2::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t)
}

/// A line of the graticule, as a pixel offset from the pane's left or top.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridLine {
    pub vertical: bool,
    pub at: f64,
}

/// The least a graticule's lines may be apart.
const GRID_SPACING: f64 = 56.0;
/// More lines on one axis than any pane is wide in steps.
const MAX_GRID_LINES: usize = 256;

/// Lines at round numbers of degrees (or units), spaced so none crowd.
pub fn grid_lines(crs: Crs, viewport: Viewport, size: Vec2) -> Vec<GridLine> {
    let top_left = viewport.to_world(Vec2::default(), size);
    let bottom_right = viewport.to_world(size, size);

    // Each axis as (data value at the pane's start, at its end), and what a
    // data value is in world units.
    let (data_x, data_y, per_unit) = match crs {
        Crs::LonLat => (
            (top_left.x * 360.0 - 180.0, bottom_right.x * 360.0 - 180.0),
            (unproject_lat(top_left.y), unproject_lat(bottom_right.y)),
            1.0 / 360.0,
        ),
        Crs::Planar => (
            (top_left.x, bottom_right.x),
            (-top_left.y, -bottom_right.y),
            1.0,
        ),
    };
    let step = nice_step(GRID_SPACING / (viewport.scale * per_unit));

    let mut lines = Vec::new();
    let mut along = |range: (f64, f64), vertical: bool, limit: f64| {
        let (lo, hi) = (
            range.0.min(range.1).max(-limit),
            range.0.max(range.1).min(limit),
        );
        let (first, last) = ((lo / step).ceil(), (hi / step).floor());
        if !(first.is_finite() && last.is_finite()) {
            return;
        }
        for index in (first as i64..=last as i64).take(MAX_GRID_LINES) {
            let at = index as f64 * step;
            let world = match (crs, vertical) {
                (Crs::LonLat, true) => Vec2::new((at + 180.0) / 360.0, 0.0),
                (Crs::LonLat, false) => crs.project(Vec2::new(0.0, at)),
                (Crs::Planar, true) => Vec2::new(at, 0.0),
                (Crs::Planar, false) => Vec2::new(0.0, -at),
            };
            let screen = viewport.to_screen(world, size);
            lines.push(GridLine {
                vertical,
                at: if vertical { screen.x } else { screen.y },
            });
        }
    };
    let (x_limit, y_limit) = match crs {
        Crs::LonLat => (180.0, MAX_LATITUDE),
        Crs::Planar => (f64::MAX, f64::MAX),
    };
    along(data_x, true, x_limit);
    along(data_y, false, y_limit);
    lines
}

fn unproject_lat(world_y: f64) -> f64 {
    let n = std::f64::consts::PI * (1.0 - 2.0 * world_y);
    n.sinh().atan().to_degrees()
}

/// The next 1, 2 or 5 times a power of ten at or above `at_least`.
fn nice_step(at_least: f64) -> f64 {
    let magnitude = 10f64.powf(at_least.log10().floor());
    [1.0, 2.0, 5.0, 10.0]
        .into_iter()
        .map(|m| m * magnitude)
        .find(|step| *step >= at_least)
        .unwrap_or(10.0 * magnitude)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PANE: Vec2 = Vec2::new(400.0, 300.0);

    fn point(x: f64, y: f64) -> Shape {
        Shape::Point(Vec2::new(x, y))
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    fn layer(crs: Crs, shapes: &[Shape]) -> Layer {
        Layer::new(crs, [(0, shapes.to_vec())])
    }

    #[test]
    fn a_layer_of_the_same_rows_reordered_covers_the_same_ground() {
        let rows = [point(2.30, 48.85), point(2.40, 48.88), point(2.20, 48.80)];
        let of = |crs, order: [usize; 3]| {
            Layer::new(
                crs,
                order
                    .iter()
                    .enumerate()
                    .map(|(row, &value)| (row, vec![rows[value].clone()])),
            )
        };
        let sorted = of(Crs::LonLat, [0, 1, 2]);
        assert!(sorted.same_ground(&of(Crs::LonLat, [2, 0, 1])));
        assert!(!sorted.same_ground(&of(Crs::Planar, [0, 1, 2])));
        let fewer = Layer::new(Crs::LonLat, [(0, vec![rows[0].clone()])]);
        assert!(!sorted.same_ground(&fewer));
    }

    #[test]
    fn every_kind_the_postgres_render_writes_is_drawn() {
        for (text, pieces) in [
            ("POINT (1 2)", 1),
            ("LINESTRING (0 0, 1 1.5, -20 3)", 1),
            ("POLYGON ((0 0, 4 0, 4 4, 0 0), (1 1, 2 1, 2 2, 1 1))", 1),
            ("MULTIPOINT (1 2, 3 4)", 2),
            ("MULTILINESTRING ((0 0, 1 1), (2 2, 3 3))", 2),
            (
                "MULTIPOLYGON (((0 0, 1 0, 1 1, 0 0)), ((5 5, 6 5, 6 6, 5 5)))",
                2,
            ),
            ("GEOMETRYCOLLECTION (POINT (1 2), LINESTRING (0 0, 1 1))", 2),
            ("POINT Z (1 2 3)", 1),
            ("POINT M (1 2 3)", 1),
            ("LINESTRING ZM (0 0 5 1, 1 1 6 1)", 1),
            ("GEOMETRYCOLLECTION Z (POINT Z (1 2 3))", 1),
        ] {
            assert_eq!(
                parse(text).map(|geometry| geometry.shapes.len()),
                Some(pieces),
                "{text}"
            );
        }
        let Some(Geometry { shapes, .. }) =
            parse("POLYGON ((0 0, 4 0, 4 4, 0 0), (1 1, 2 1, 2 2, 1 1))")
        else {
            panic!("polygon did not parse");
        };
        let [Shape::Polygon(rings)] = shapes.as_slice() else {
            panic!("{shapes:?}");
        };
        assert_eq!(rings[1][1], Vec2::new(2.0, 1.0));
        let shapes = |text| parse(text).map(|geometry| geometry.shapes);
        assert_eq!(shapes("POINT Z (1 2 3)"), Some(vec![point(1.0, 2.0)]));
    }

    #[test]
    fn empty_geometries_draw_as_nothing() {
        for text in [
            "POINT EMPTY",
            "LINESTRING EMPTY",
            "POLYGON EMPTY",
            "MULTIPOLYGON EMPTY",
            "GEOMETRYCOLLECTION EMPTY",
            "POINT Z EMPTY",
        ] {
            assert_eq!(
                parse(text).map(|geometry| geometry.shapes),
                Some(Vec::new()),
                "{text}"
            );
        }
    }

    #[test]
    fn text_that_is_not_a_drawable_geometry_is_refused() {
        for text in [
            "",
            "NULL",
            "hello",
            "POINT (1)",
            "POINT (1 2",
            "LINESTRING (0 0, 1",
            "CIRCULARSTRING (0 0, 1 1, 2 0)",
            "POINT (NaN 1)",
            "POINT (inf 1)",
            "POINT (1e999 2)",
            "SRID=;POINT (1 2)",
            "SRID=3857 POINT (1 2)",
            "SRID=-1;POINT (1 2)",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }

    #[test]
    fn nesting_without_end_does_not_overflow_the_stack() {
        let deep = "GEOMETRYCOLLECTION (".repeat(100_000);
        assert_eq!(parse(&deep), None);
    }

    #[test]
    fn geography_is_always_degrees_and_geometry_only_while_it_fits_the_globe() {
        let detect = |data_type, text| Crs::detect(data_type, &parse(text).unwrap());
        let far = "POINT (500000 4000000)";
        assert_eq!(detect("geography", far), Crs::LonLat);
        assert_eq!(detect("geometry", far), Crs::Planar);
        let legacy = "SRID=8307;POINT (10 20)";
        assert_eq!(detect("MDSYS.SDO_GEOMETRY", legacy), Crs::LonLat);
        assert_eq!(detect("geometry", legacy), Crs::Planar);
        assert_eq!(detect("geometry", "POINT (-122.4 37.8)"), Crs::LonLat);
        assert_eq!(detect("geometry", "POINT (10 91)"), Crs::Planar);
    }

    #[test]
    fn a_geometry_s_srid_decides_before_its_numbers_do() {
        let detect = |text| Crs::detect("geometry", &parse(text).unwrap());
        assert_eq!(parse("SRID=3857;POINT (10 20)").unwrap().srid, Some(3857));
        assert_eq!(detect("SRID=3857;POINT (10 20)"), Crs::Planar);
        assert_eq!(detect("SRID=4326;POINT (10 20)"), Crs::LonLat);
        assert_eq!(detect("SRID=0;POINT (10 20)"), Crs::LonLat);
        assert_eq!(detect("POINT (10 20)"), Crs::LonLat);
    }

    #[test]
    fn mercator_puts_the_origin_in_the_middle_and_the_poles_at_the_edges() {
        let middle = Crs::LonLat.project(Vec2::new(0.0, 0.0));
        assert!(close(middle.x, 0.5) && close(middle.y, 0.5));
        let corner = Crs::LonLat.project(Vec2::new(180.0, 90.0));
        assert!(close(corner.x, 1.0) && corner.y.abs() < 1e-9);
        assert!(Crs::LonLat.project(Vec2::new(0.0, -90.0)).y <= 1.0 + 1e-9);
    }

    #[test]
    fn planar_keeps_north_up_on_a_screen_that_counts_down() {
        let high = Crs::Planar.project(Vec2::new(3.0, 10.0));
        let low = Crs::Planar.project(Vec2::new(3.0, 2.0));
        assert!(high.y < low.y);
    }

    #[test]
    fn a_fit_shows_every_corner_inside_the_margin() {
        let shapes = [Shape::Line(vec![
            Vec2::new(-10.0, -5.0),
            Vec2::new(20.0, 15.0),
        ])];
        let view = Viewport::fit(&layer(Crs::LonLat, &shapes), PANE, 20.0);
        for at in shapes[0].coords() {
            let on = view.to_screen(Crs::LonLat.project(at), PANE);
            assert!(on.x >= 19.9 && on.x <= PANE.x - 19.9, "{on:?}");
            assert!(on.y >= 19.9 && on.y <= PANE.y - 19.9, "{on:?}");
        }
    }

    #[test]
    fn a_lone_point_gets_a_neighbourhood_not_an_infinite_zoom() {
        let view = Viewport::fit(&layer(Crs::LonLat, &[point(2.35, 48.85)]), PANE, 20.0);
        assert!(close(view.scale, POINT_SCALE));
        let at = view.to_screen(Crs::LonLat.project(Vec2::new(2.35, 48.85)), PANE);
        assert!(close(at.x, PANE.x / 2.0) && close(at.y, PANE.y / 2.0));

        let planar = Viewport::fit(
            &layer(Crs::Planar, &[point(500_000.0, 4_000_000.0)]),
            PANE,
            20.0,
        );
        assert!(planar.scale.is_finite() && planar.scale > 0.0);
    }

    #[test]
    fn zooming_keeps_the_point_under_the_cursor_where_it_was() {
        let mut view = Viewport {
            centre: Vec2::new(0.4, 0.45),
            scale: 2000.0,
        };
        let anchor = Vec2::new(310.0, 80.0);
        let before = view.to_world(anchor, PANE);
        view.zoom_at(Crs::LonLat, anchor, PANE, 1.7, 0.0);
        let after = view.to_world(anchor, PANE);
        assert!(close(before.x, after.x) && close(before.y, after.y));
        assert!(close(view.scale, 3400.0));
    }

    #[test]
    fn zoom_stops_at_the_ends_of_the_tile_pyramid() {
        let mut view = Viewport {
            centre: Vec2::new(0.5, 0.5),
            scale: 512.0,
        };
        view.zoom_at(Crs::LonLat, Vec2::new(200.0, 150.0), PANE, 1e9, 0.0);
        assert!(close(view.scale, TILE_SIZE * f64::from(MAX_ZOOM).exp2()));
        view.zoom_at(Crs::LonLat, Vec2::new(200.0, 150.0), PANE, 1e-12, 0.0);
        assert!(close(view.scale, TILE_SIZE * MIN_ZOOM.exp2()));
    }

    #[test]
    fn dragging_moves_the_map_with_the_pointer() {
        let mut view = Viewport {
            centre: Vec2::new(0.5, 0.5),
            scale: 1000.0,
        };
        let at = Vec2::new(0.6, 0.5);
        let before = view.to_screen(at, PANE);
        view.pan(Vec2::new(30.0, -10.0));
        let after = view.to_screen(at, PANE);
        assert!(close(after.x - before.x, 30.0) && close(after.y - before.y, -10.0));
    }

    #[test]
    fn the_whole_world_is_one_tile_and_a_closer_view_is_only_what_it_needs() {
        let world = Viewport {
            centre: Vec2::new(0.5, 0.5),
            scale: 256.0,
        };
        let tiles = visible_tiles(world, Vec2::new(256.0, 256.0));
        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].tile, Tile { z: 0, x: 0, y: 0 });

        let near = Viewport::fit(&layer(Crs::LonLat, &[point(2.35, 48.85)]), PANE, 20.0);
        let tiles = visible_tiles(near, PANE);
        assert!(tiles.len() <= 9, "{}", tiles.len());
        assert!(tiles.iter().all(|t| t.tile.z == 14));
        for corner in [Vec2::default(), PANE] {
            let covered = tiles.iter().any(|t| {
                corner.x >= t.origin.x - 1e-6
                    && corner.x <= t.origin.x + t.size + 1e-6
                    && corner.y >= t.origin.y - 1e-6
                    && corner.y <= t.origin.y + t.size + 1e-6
            });
            assert!(covered, "{corner:?}");
        }
    }

    #[test]
    fn tiles_past_the_antimeridian_name_the_one_copy_the_server_has() {
        let view = Viewport {
            centre: Vec2::new(1.0, 0.5),
            scale: 1024.0,
        };
        let tiles = visible_tiles(view, PANE);
        let n = 1u32 << tiles[0].tile.z;
        assert!(tiles.iter().all(|t| t.tile.x < n && t.tile.y < n));
    }

    #[test]
    fn grid_lines_sit_on_round_degrees_and_keep_their_distance() {
        let view = Viewport {
            centre: Vec2::new(0.5, 0.5),
            scale: 256.0 * 4.0,
        };
        let lines = grid_lines(Crs::LonLat, view, PANE);
        let mut verticals: Vec<f64> = lines.iter().filter(|l| l.vertical).map(|l| l.at).collect();
        verticals.sort_by(f64::total_cmp);
        assert!(verticals.len() >= 2);
        assert!(
            verticals
                .windows(2)
                .all(|w| w[1] - w[0] >= GRID_SPACING - 1e-6)
        );
        // 0 degrees is a line, and the pane is centred on it.
        assert!(verticals.iter().any(|at| (at - PANE.x / 2.0).abs() < 1e-6));
        assert!(lines.iter().any(|l| !l.vertical));
    }

    #[test]
    fn planar_grid_lines_follow_the_data_units() {
        let view = Viewport {
            centre: Vec2::new(0.0, 0.0),
            scale: 10.0,
        };
        let lines = grid_lines(Crs::Planar, view, PANE);
        assert!(
            lines
                .iter()
                .any(|l| l.vertical && (l.at - PANE.x / 2.0).abs() < 1e-6)
        );
        let gap = lines
            .iter()
            .filter(|l| l.vertical)
            .map(|l| l.at)
            .fold((f64::MAX, f64::MIN), |(lo, hi), at| {
                (lo.min(at), hi.max(at))
            });
        assert!(gap.1 > gap.0);
    }

    #[test]
    fn a_plane_far_from_its_origin_draws_a_bounded_grid_however_far_it_zooms() {
        let fitted = |shapes: &[Shape]| {
            let view = Viewport::fit(&layer(Crs::Planar, shapes), PANE, 20.0);
            assert!(grid_lines(Crs::Planar, view, PANE).len() <= 2 * MAX_GRID_LINES);
            view
        };
        fitted(&[point(1e20, 1e20)]);
        fitted(&[Shape::Line(vec![
            Vec2::new(500_000.0, 4_000_000.0),
            Vec2::new(500_000.000_000_001, 4_000_000.0),
        ])]);

        let far = [point(6_250_000.0, 6_250_000.0)];
        let mut view = fitted(&far);
        let centre = Vec2::new(PANE.x / 2.0, PANE.y / 2.0);
        for _ in 0..100 {
            view.zoom_at(
                Crs::Planar,
                centre,
                PANE,
                10.0,
                layer(Crs::Planar, &far).reach(),
            );
        }
        // A pixel stays coarser than what the coordinates can tell apart.
        assert!(1.0 / view.scale > 6_250_000.0 * f64::EPSILON);
        let lines = grid_lines(Crs::Planar, view, PANE);
        assert!(!lines.is_empty() && lines.len() <= 2 * MAX_GRID_LINES);
    }

    /// Where a polyline crosses the vertical `x`, if it does.
    fn y_at(line: &[Vec2], x: f64) -> Option<f64> {
        line.windows(2).find_map(|pair| {
            let (a, b) = (pair[0], pair[1]);
            let t = (x - a.x) / (b.x - a.x);
            (0.0..=1.0).contains(&t).then_some(a.y + (b.y - a.y) * t)
        })
    }

    #[test]
    fn a_line_cut_at_the_pane_keeps_its_course_however_deep_the_zoom() {
        let pane = Vec2::new(400.0, 200.0);
        let line = vec![Vec2::new(-300.0, 200.0), Vec2::new(300.0, -200.0)];
        let shapes = [Shape::Line(line.clone())];
        let crs = Crs::Planar;
        let mut view = Viewport::fit(&layer(crs, &shapes), pane, 24.0);
        let centre = Vec2::new(pane.x / 2.0, pane.y / 2.0);
        view.zoom_at(crs, centre, pane, 500.0, layer(crs, &shapes).reach());
        let screen: Vec<Vec2> = line
            .iter()
            .map(|at| view.to_screen(crs.project(*at), pane))
            .collect();

        let runs = clip_line(&screen, pane_clip(pane));
        assert_eq!(runs.len(), 1);
        let clip = pane_clip(pane);
        assert!(runs[0].iter().all(|at| clip.contains(*at)), "{runs:?}");
        let truth = y_at(&screen, 100.0).unwrap();
        let drawn = y_at(&runs[0], 100.0).unwrap();
        assert!((truth - drawn).abs() < 1e-6, "{truth} {drawn}");
    }

    #[test]
    fn a_plane_at_the_limits_of_f64_stays_finite_however_it_is_dragged_and_zoomed() {
        let crs = Crs::Planar;
        let shapes = [Shape::Line(vec![
            Vec2::new(-1e300, 0.0),
            Vec2::new(1e300, 0.0),
        ])];
        let mut view = Viewport::fit(&layer(crs, &shapes), PANE, 20.0);
        let centre = Vec2::new(PANE.x / 2.0, PANE.y / 2.0);
        for _ in 0..40 {
            view.zoom_at(crs, centre, PANE, 0.1, layer(crs, &shapes).reach());
        }
        view.pan(Vec2::new(1.0, 1.0));
        view.zoom_at(
            crs,
            Vec2::new(10.0, 10.0),
            PANE,
            0.1,
            layer(crs, &shapes).reach(),
        );
        view.zoom_at(
            crs,
            Vec2::new(10.0, 10.0),
            PANE,
            10.0,
            layer(crs, &shapes).reach(),
        );
        assert!(
            view.centre.x.is_finite() && view.centre.y.is_finite(),
            "{view:?}"
        );
        assert!(view.scale.is_finite() && view.scale > 0.0, "{view:?}");
    }

    #[test]
    fn a_long_line_across_the_origin_still_crosses_the_pane_at_the_deepest_zoom() {
        let pane = Vec2::new(400.0, 200.0);
        let crs = Crs::Planar;
        let line = vec![Vec2::new(-1e8, 0.0), Vec2::new(1e8, 0.0)];
        let ring = vec![
            Vec2::new(-1e8, -1e8),
            Vec2::new(1e8, -1e8),
            Vec2::new(1e8, 1e8),
            Vec2::new(-1e8, 1e8),
        ];
        let shapes = [
            Shape::Line(line.clone()),
            Shape::Polygon(vec![ring.clone()]),
        ];
        let mut view = Viewport::fit(&layer(crs, &shapes), pane, 24.0);
        let centre = Vec2::new(pane.x / 2.0, pane.y / 2.0);
        for _ in 0..40 {
            view.zoom_at(crs, centre, pane, 10.0, layer(crs, &shapes).reach());
        }
        let on_screen = |coords: &[Vec2]| -> Vec<Vec2> {
            coords
                .iter()
                .map(|at| view.to_screen(crs.project(*at), pane))
                .collect()
        };
        let clip = pane_clip(pane);

        let runs = clip_line(&on_screen(&line), clip);
        assert_eq!(runs.len(), 1, "{runs:?}");
        let (start, end) = (runs[0][0], runs[0][runs[0].len() - 1]);
        assert!(start.x <= 0.0 && end.x >= pane.x, "{runs:?}");

        let cut = clip_ring(&on_screen(&ring), clip);
        for at in [
            Vec2::new(1.0, 1.0),
            centre,
            Vec2::new(pane.x - 1.0, pane.y - 1.0),
        ] {
            assert!(filled(std::slice::from_ref(&cut), at), "{cut:?}");
        }
    }

    #[test]
    fn a_line_that_leaves_the_pane_and_comes_back_is_two_runs() {
        let pane = Vec2::new(100.0, 100.0);
        let line = [
            Vec2::new(10.0, 50.0),
            Vec2::new(500.0, 50.0),
            Vec2::new(500.0, 60.0),
            Vec2::new(10.0, 60.0),
        ];
        let runs = clip_line(&line, pane_clip(pane));
        assert_eq!(runs.len(), 2, "{runs:?}");
        assert!(
            clip_line(
                &[Vec2::new(-500.0, 0.0), Vec2::new(-400.0, 9.0)],
                pane_clip(pane)
            )
            .is_empty()
        );
    }

    #[test]
    fn a_polygon_larger_than_the_pane_still_fills_it_and_a_hole_stays_a_hole() {
        let pane = Vec2::new(400.0, 200.0);
        let clip = pane_clip(pane);
        let square = |half: f64, at: Vec2| {
            vec![
                Vec2::new(at.x - half, at.y - half),
                Vec2::new(at.x + half, at.y - half),
                Vec2::new(at.x + half, at.y + half),
                Vec2::new(at.x - half, at.y + half),
                Vec2::new(at.x - half, at.y - half),
            ]
        };
        let centre = Vec2::new(200.0, 100.0);
        let outer = clip_ring(&square(1e7, centre), clip);
        assert!(outer.iter().all(|at| clip.contains(*at)));
        for at in [centre, Vec2::new(1.0, 1.0), Vec2::new(399.0, 199.0)] {
            assert!(filled(std::slice::from_ref(&outer), at), "{at:?}");
        }

        // A hole across the pane's left edge, and one larger than the pane.
        let rings = [
            outer.clone(),
            clip_ring(&square(50.0, Vec2::new(0.0, 100.0)), clip),
        ];
        assert!(!filled(&rings, Vec2::new(10.0, 100.0)));
        assert!(filled(&rings, Vec2::new(300.0, 100.0)));
        let rings = [outer, clip_ring(&square(1e6, centre), clip)];
        assert!(!filled(&rings, centre));
    }

    #[test]
    fn a_click_picks_the_row_drawn_on_top() {
        let square = |left: f64, bottom: f64, side: f64| {
            vec![
                Vec2::new(left, bottom),
                Vec2::new(left + side, bottom),
                Vec2::new(left + side, bottom + side),
                Vec2::new(left, bottom + side),
                Vec2::new(left, bottom),
            ]
        };
        let layer = Layer::new(
            Crs::Planar,
            [
                (
                    0,
                    vec![Shape::Polygon(vec![
                        square(-100.0, -100.0, 200.0),
                        square(50.0, 50.0, 20.0),
                    ])],
                ),
                (
                    1,
                    vec![Shape::Line(vec![
                        Vec2::new(-80.0, 0.0),
                        Vec2::new(80.0, 0.0),
                    ])],
                ),
                (2, vec![point(0.0, 0.0)]),
                (3, vec![Shape::Polygon(vec![square(-90.0, -90.0, 40.0)])]),
                (4, vec![Shape::Polygon(vec![square(-80.0, -80.0, 40.0)])]),
            ],
        );
        // One unit a pixel, so a coordinate is its pixel off the pane's
        // middle, y up.
        let view = Viewport {
            centre: Vec2::default(),
            scale: 1.0,
        };
        let pick = |x: f64, y: f64, on_top| {
            hit(
                &layer,
                view,
                PANE,
                Vec2::new(200.0 + x, 150.0 - y),
                6.0,
                on_top,
            )
        };
        assert_eq!(pick(2.0, 3.0, None), Some(2), "a point over its line");
        assert_eq!(pick(40.0, 4.0, None), Some(1), "a line over its polygon");
        assert_eq!(pick(-30.0, 60.0, None), Some(0), "inside a polygon");
        assert_eq!(pick(60.0, 60.0, None), None, "inside its hole");
        assert_eq!(pick(52.0, 60.0, None), Some(0), "on the hole's edge");
        assert_eq!(pick(150.0, 0.0, None), None, "outside everything");
        assert_eq!(pick(-60.0, -60.0, None), Some(4), "the later row");
        assert_eq!(pick(-60.0, -60.0, Some(3)), Some(3), "the selected row");
        assert_eq!(
            pick(2.0, 3.0, Some(3)),
            Some(2),
            "a point over the selection"
        );
    }

    #[test]
    fn a_column_is_degrees_only_while_every_value_is() {
        let crs = |data_type: &str, texts: &[&str]| {
            column_layer(data_type, texts.iter().copied().enumerate()).crs
        };
        let degrees = ["SRID=4326;POINT (10 20)", "POINT (-122.4 37.8)"];
        assert_eq!(crs("geometry", &degrees), Crs::LonLat);
        let mixed = ["POINT (-122.4 37.8)", "SRID=3857;POINT (10 20)"];
        assert_eq!(crs("geometry", &mixed), Crs::Planar);
        let far = ["POINT (-122.4 37.8)", "POINT (500000 4000000)"];
        assert_eq!(crs("geometry", &far), Crs::Planar);
        assert_eq!(crs("geography", &far), Crs::LonLat);
        // What does not draw has no say in what the rest are.
        let unreadable = [
            "POINT (-122.4 37.8)",
            "CIRCULARSTRING (0 0, 1 1, 2 0)",
            "SRID=3857;POINT EMPTY",
        ];
        assert_eq!(crs("geometry", &unreadable), Crs::LonLat);
    }

    #[test]
    fn a_column_draws_the_rows_that_parse_and_counts_only_those() {
        let layer = column_layer(
            "geometry",
            [
                (0, "POINT (1 2)"),
                (2, "POINT EMPTY"),
                (3, "not wkt"),
                (7, "LINESTRING (0 0, 1 1)"),
            ],
        );
        let rows: Vec<usize> = layer.features.iter().map(|feature| feature.row).collect();
        assert_eq!(rows, [0, 7]);
    }

    #[test]
    fn a_layer_keeps_each_value_s_row_and_leaves_out_what_does_not_draw() {
        let layer = Layer::new(
            Crs::Planar,
            [
                (0, vec![point(1.0, 2.0)]),
                (1, Vec::new()),
                (5, vec![point(3.0, 4.0)]),
            ],
        );
        let rows: Vec<usize> = layer.features.iter().map(|feature| feature.row).collect();
        assert_eq!(rows, [0, 5]);
        let order: Vec<usize> = layer
            .drawing_order(Some(0))
            .map(|index| layer.features[index].row)
            .collect();
        assert_eq!(order, [5, 0]);
        let fitted = Viewport::fit(&layer, PANE, 20.0);
        for feature in &layer.features {
            assert!(pane_clip(PANE).contains(fitted.to_screen(feature.bounds.min, PANE)));
        }
    }

    #[test]
    fn thinning_drops_what_the_eye_cannot_tell_apart_and_keeps_the_ends() {
        let line: Vec<Vec2> = (0..=100)
            .map(|at| Vec2::new(f64::from(at) * 0.1, 0.0))
            .collect();
        let kept = thin(&line, 1.0);
        assert_eq!(kept.first(), line.first());
        assert_eq!(kept.last(), line.last());
        assert!(kept.len() <= 12, "{}", kept.len());
        assert_eq!(thin(&line, 0.01).len(), line.len());
    }

    #[test]
    fn a_shape_smaller_than_the_eye_can_split_draws_and_is_picked_as_a_point() {
        let tiny = Shape::Polygon(vec![vec![
            Vec2::new(10.0, 10.0),
            Vec2::new(10.4, 10.0),
            Vec2::new(10.4, 10.4),
            Vec2::new(10.0, 10.4),
            Vec2::new(10.0, 10.0),
        ]]);
        assert_eq!(tiny.drawn(1.0), point(10.2, 10.2));
        assert!(matches!(tiny.drawn(100.0), Shape::Polygon(rings) if rings[0].len() == 5));
        let layer = Layer::new(
            Crs::Planar,
            [
                (0, vec![tiny]),
                (
                    1,
                    vec![Shape::Line(vec![
                        Vec2::new(-50.0, 10.2),
                        Vec2::new(50.0, 10.2),
                    ])],
                ),
            ],
        );
        let view = Viewport {
            centre: Vec2::default(),
            scale: 1.0,
        };
        // Beside the polygon, on the line, as close to both: the point it
        // draws as is on top of the line.
        let beside = Vec2::new(200.0 + 10.2, 150.0 - 15.0);
        assert_eq!(hit(&layer, view, PANE, beside, 6.0, None), Some(0));
    }

    #[test]
    fn steps_are_one_two_or_five_of_a_power_of_ten() {
        assert!(close(nice_step(0.8), 1.0));
        assert!(close(nice_step(1.1), 2.0));
        assert!(close(nice_step(3.0), 5.0));
        assert!(close(nice_step(7.0), 10.0));
        assert!(close(nice_step(0.03), 0.05));
    }
}
