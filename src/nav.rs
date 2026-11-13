//! Road navigation on the road graph of the original MiniMap (`roads.bin`,
//! `water-mask.bin`). Pure computation, no platform code.

use anyhow::{bail, Context, Result};
use flate2::read::GzDecoder;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::io::Read;
use std::path::Path;

/// Metres across the map in x and y (normalised map units → metres).
const SCALE_X: f64 = 1521618.0 / 100.0;
const SCALE_Y: f64 = 1523618.0 / 100.0;
/// Paved, dirt and unknown road speeds (m/s) for the quickest route and the ETA.
const SPEEDS: [f64; 3] = [60.0 / 3.6, 30.0 / 3.6, 20.0 / 3.6];
/// Speed off road (to and from the nearest road).
const OFFROAD_SPEED: f64 = 15.0 / 3.6;
/// Farther than this from any road, the route is a straight line.
const MAX_SNAP_M: f64 = 3500.0;

pub type Pt = (f32, f32);

/// Navigation target: a POI or a point picked on the map.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub point: Pt,
    pub name: String,
}

pub fn metres(a: Pt, b: Pt) -> f64 {
    let dx = (b.0 - a.0) as f64 * SCALE_X;
    let dy = (b.1 - a.1) as f64 * SCALE_Y;
    (dx * dx + dy * dy).sqrt()
}

/// "850 m" or "1,2 km".
pub fn format_distance(m: f64) -> String {
    if m < 1000.0 {
        format!("{:.0} m", (m / 10.0).round() * 10.0)
    } else {
        format!("{:.1} km", m / 1000.0).replace('.', ",")
    }
}

/// "1 min", "12 min", "1 h 05 min".
pub fn format_duration(seconds: f64) -> String {
    let minutes = (seconds / 60.0).ceil().max(1.0) as u64;
    if minutes < 60 { format!("{minutes} min") } else { format!("{} h {:02} min", minutes / 60, minutes % 60) }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Surface {
    Paved = 0,
    Dirt = 1,
    Unknown = 2,
}

struct Edge {
    u: u32,
    v: u32,
    len: f32,
    /// Metres per unit of geometric length, to map positions along the polyline to `len`.
    stretch: f32,
    surface: Surface,
    bridge: bool,
    points: Vec<Pt>,
}

impl Edge {
    fn cost(&self, metres: f64) -> f64 {
        metres / SPEEDS[self.surface as usize]
    }
}

struct Water {
    width: usize,
    height: usize,
    bits: Vec<u8>,
}

impl Water {
    fn load(path: &Path) -> Result<Water> {
        let data = gunzip(path)?;
        if data.len() < 12 || &data[0..4] != b"WATR" {
            bail!("water-mask.bin: invalid header");
        }
        let width = i32::from_le_bytes(data[4..8].try_into()?) as usize;
        let height = i32::from_le_bytes(data[8..12].try_into()?) as usize;
        if !(1..=8192).contains(&width) || !(1..=8192).contains(&height) || data.len() < 12 + (width * height).div_ceil(8) {
            bail!("water-mask.bin: invalid size");
        }
        Ok(Water { width, height, bits: data[12..].to_vec() })
    }

    fn wet(&self, p: Pt) -> bool {
        if !(0.0..1.0).contains(&p.0) || !(0.0..1.0).contains(&p.1) {
            return true;
        }
        let i = (p.1 * self.height as f32) as usize * self.width + (p.0 * self.width as f32) as usize;
        self.bits[i >> 3] & (1 << (i & 7)) != 0
    }

    /// No water between a and b (sampled at half-cell spacing).
    fn dry_line(&self, a: Pt, b: Pt) -> bool {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let n = ((dx.abs() * self.width as f32).max(dy.abs() * self.height as f32) * 2.0).ceil().max(1.0) as usize;
        if n > 32768 {
            return false;
        }
        (0..=n).all(|i| {
            let t = i as f32 / n as f32;
            !self.wet((a.0 + dx * t, a.1 + dy * t))
        })
    }
}

fn gunzip(path: &Path) -> Result<Vec<u8>> {
    let file = std::fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let mut data = Vec::new();
    GzDecoder::new(file).read_to_end(&mut data).with_context(|| format!("{} is not a gzip file", path.display()))?;
    Ok(data)
}

/// A point on an edge: segment index and fraction within it.
#[derive(Clone, Copy, Debug)]
struct Snap {
    edge: usize,
    seg: usize,
    t: f32,
    point: Pt,
    dist: f64,
}

#[derive(Clone, Debug)]
pub struct Route {
    /// Player → road → … → road → target, in map coordinates.
    pub points: Vec<Pt>,
    pub metres: f64,
    pub seconds: f64,
    /// False when no road connects: a straight line.
    pub on_roads: bool,
}

impl Route {
    pub fn straight(from: Pt, to: Pt) -> Route {
        let m = metres(from, to);
        Route { points: vec![from, to], metres: m, seconds: m / OFFROAD_SPEED, on_roads: false }
    }

}

/// Closest point to p on segment a–b, and its fraction t.
fn project(p: Pt, a: Pt, b: Pt) -> (Pt, f32) {
    // Work in metres so the projection is not skewed by the slightly different x/y scale.
    let (ax, ay) = (a.0 as f64 * SCALE_X, a.1 as f64 * SCALE_Y);
    let (bx, by) = (b.0 as f64 * SCALE_X, b.1 as f64 * SCALE_Y);
    let (px, py) = (p.0 as f64 * SCALE_X, p.1 as f64 * SCALE_Y);
    let (dx, dy) = (bx - ax, by - ay);
    let l2 = dx * dx + dy * dy;
    let t = if l2 > 1e-9 { (((px - ax) * dx + (py - ay) * dy) / l2).clamp(0.0, 1.0) } else { 0.0 };
    ((a.0 + (b.0 - a.0) * t as f32, a.1 + (b.1 - a.1) * t as f32), t as f32)
}

#[derive(PartialEq)]
struct Open(f64, u32);
impl Eq for Open {}
impl Ord for Open {
    fn cmp(&self, o: &Self) -> Ordering {
        o.0.partial_cmp(&self.0).unwrap_or(Ordering::Equal)
    }
}
impl PartialOrd for Open {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

pub struct Roads {
    nodes: Vec<Pt>,
    edges: Vec<Edge>,
    /// Per node: (neighbour, edge index).
    adj: Vec<Vec<(u32, u32)>>,
    component: Vec<u32>,
    grid_res: usize,
    grid: Vec<Vec<u16>>,
    water: Option<Water>,
    /// Smallest road length per straight metre: keeps the A* heuristic admissible.
    h_factor: f64,
}

impl Roads {
    pub fn load(data_dir: &Path) -> Result<Roads> {
        let d = gunzip(&data_dir.join("roads.bin"))?;
        let mut r = Reader { d: &d, pos: 0 };
        if r.take(4)? != b"ROAD" {
            bail!("roads.bin: invalid header");
        }
        let version = r.u32()?;
        if !(2..=4).contains(&version) {
            bail!("roads.bin: unsupported version {version}");
        }
        let (node_count, edge_count, grid_res) = (r.u32()? as usize, r.u32()? as usize, r.u32()? as usize);
        if !(1..=100_000).contains(&node_count) || !(1..=60_000).contains(&edge_count) || !(1..=512).contains(&grid_res) {
            bail!("roads.bin: counts out of range");
        }
        let mut nodes = Vec::with_capacity(node_count);
        for _ in 0..node_count {
            nodes.push((r.coord()?, r.coord()?));
        }
        let mut edges = Vec::with_capacity(edge_count);
        let mut adj = vec![Vec::new(); node_count];
        for i in 0..edge_count {
            let (u, v, len) = (r.u32()?, r.u32()?, r.f32()?);
            if u as usize >= node_count || v as usize >= node_count || !(len > 0.0 && len < 100_000.0) {
                bail!("roads.bin: invalid edge {i}");
            }
            let flags = if version >= 3 { r.take(1)?[0] } else { 0 };
            let n = r.u16()? as usize;
            if n < 2 {
                bail!("roads.bin: edge {i} without geometry");
            }
            let mut points = Vec::with_capacity(n);
            for _ in 0..n {
                points.push((r.coord()?, r.coord()?));
            }
            let geometric: f64 = points.windows(2).map(|w| metres(w[0], w[1])).sum();
            let surface = if version < 4 || flags & 4 != 0 {
                Surface::Unknown
            } else if flags & 2 != 0 {
                Surface::Dirt
            } else {
                Surface::Paved
            };
            let stretch = if geometric > 0.0 { (len as f64 / geometric) as f32 } else { 1.0 };
            edges.push(Edge { u, v, len, stretch, surface, bridge: flags & 1 != 0, points });
            adj[u as usize].push((v, i as u32));
            adj[v as usize].push((u, i as u32));
        }
        let mut grid = Vec::with_capacity(grid_res * grid_res);
        for _ in 0..grid_res * grid_res {
            let n = r.u16()? as usize;
            let mut cell = Vec::with_capacity(n);
            for _ in 0..n {
                let e = r.u16()?;
                if e as usize >= edge_count {
                    bail!("roads.bin: invalid index");
                }
                cell.push(e);
            }
            grid.push(cell);
        }
        // Connected components: a target is only snapped to roads reachable from the player.
        let mut component = vec![u32::MAX; node_count];
        let mut next = 0;
        for start in 0..node_count {
            if component[start] != u32::MAX {
                continue;
            }
            let mut stack = vec![start];
            component[start] = next;
            while let Some(n) = stack.pop() {
                for &(m, _) in &adj[n] {
                    if component[m as usize] == u32::MAX {
                        component[m as usize] = next;
                        stack.push(m as usize);
                    }
                }
            }
            next += 1;
        }
        let water = Water::load(&data_dir.join("water-mask.bin")).map_err(|e| eprintln!("navigation without water mask: {e:#}")).ok();
        let h_factor = edges.iter().map(|e| e.stretch as f64).fold(1.0, f64::min).max(0.05);
        Ok(Roads { nodes, edges, adj, component, grid_res, grid, water, h_factor })
    }

    /// Nearest road point to p (optionally only in one component), not across water.
    fn snap(&self, p: Pt, component: Option<u32>) -> Option<Snap> {
        let res = self.grid_res as i64;
        let cell_m = SCALE_X / self.grid_res as f64;
        let (gx, gy) = (((p.0 as f64 * res as f64) as i64).clamp(0, res - 1), ((p.1 as f64 * res as f64) as i64).clamp(0, res - 1));
        let max_r = (MAX_SNAP_M / cell_m).ceil() as i64;
        let mut best: Option<Snap> = None;
        let mut seen = std::collections::HashSet::new();
        for r in 0..=max_r {
            for dy in -r..=r {
                for dx in -r..=r {
                    if dx.abs() != r && dy.abs() != r {
                        continue;
                    }
                    let (cx, cy) = (gx + dx, gy + dy);
                    if cx < 0 || cy < 0 || cx >= res || cy >= res {
                        continue;
                    }
                    for &e in &self.grid[(cy * res + cx) as usize] {
                        if !seen.insert(e) {
                            continue;
                        }
                        let edge = &self.edges[e as usize];
                        if component.is_some_and(|c| self.component[edge.u as usize] != c) {
                            continue;
                        }
                        for (seg, w) in edge.points.windows(2).enumerate() {
                            let (q, t) = project(p, w[0], w[1]);
                            let dist = metres(p, q);
                            if dist > MAX_SNAP_M || best.is_some_and(|b| b.dist <= dist) {
                                continue;
                            }
                            let dry = self.water.as_ref().is_none_or(|w| w.dry_line(p, q)) || (edge.bridge && dist <= 8.0);
                            if dry {
                                best = Some(Snap { edge: e as usize, seg, t, point: q, dist });
                            }
                        }
                    }
                }
            }
            // Cells of later rings are at least (r - 1) cells away.
            if best.is_some_and(|b| b.dist < (r - 1).max(0) as f64 * cell_m) {
                break;
            }
        }
        best
    }

    /// Road metres from the edge's u end to the snap point.
    fn offset(&self, s: &Snap) -> f64 {
        let e = &self.edges[s.edge];
        let mut m: f64 = e.points.windows(2).take(s.seg).map(|w| metres(w[0], w[1])).sum();
        m += metres(e.points[s.seg], s.point);
        (m * e.stretch as f64).min(e.len as f64)
    }

    /// Geometry from the snap point to the u end (`to_u`) or the v end.
    fn partial(&self, s: &Snap, to_u: bool) -> Vec<Pt> {
        let pts = &self.edges[s.edge].points;
        let mut out = vec![s.point];
        if to_u {
            out.extend(pts[..=s.seg].iter().rev());
        } else {
            out.extend(&pts[s.seg + 1..]);
        }
        out
    }

    /// Quickest road route from `from` to `to` (map coordinates).
    pub fn route(&self, from: Pt, to: Pt) -> Route {
        let direct = metres(from, to);
        let Some(a) = self.snap(from, None) else { return Route::straight(from, to) };
        let comp = self.component[self.edges[a.edge].u as usize];
        let Some(b) = self.snap(to, Some(comp)) else { return Route::straight(from, to) };
        // Close by, or walking to the roads is longer than going straight: no road route.
        if direct < 250.0 || a.dist + b.dist >= direct {
            return Route::straight(from, to);
        }
        let (ea, eb) = (&self.edges[a.edge], &self.edges[b.edge]);
        let (oa, ob) = (self.offset(&a), self.offset(&b));

        let mut road: Vec<Pt>;
        let mut road_secs;
        let mut road_m;
        if a.edge == b.edge {
            let forward = (a.seg, a.t) <= (b.seg, b.t);
            road = vec![a.point];
            if forward {
                road.extend(&ea.points[a.seg + 1..=b.seg]);
            } else {
                road.extend(ea.points[b.seg + 1..=a.seg].iter().rev());
            }
            road.push(b.point);
            road_m = (ob - oa).abs();
            road_secs = ea.cost(road_m);
        } else {
            // A* from the two ends of a's edge to the two ends of b's edge.
            let n = self.nodes.len();
            let mut g = vec![f64::INFINITY; n];
            let mut came: Vec<Option<(u32, u32)>> = vec![None; n];
            let mut heap = BinaryHeap::new();
            let goal = self.nodes[eb.u as usize];
            let h = |node: u32| metres(self.nodes[node as usize], goal) * self.h_factor / SPEEDS[0];
            for (node, m) in [(ea.u, oa), (ea.v, ea.len as f64 - oa)] {
                let c = ea.cost(m);
                if c < g[node as usize] {
                    g[node as usize] = c;
                    heap.push(Open(c + h(node), node));
                }
            }
            // Finishing at u costs `ob` on b's edge, at v `len - ob`.
            let finish = |node: u32| -> Option<f64> {
                if node == eb.u {
                    Some(eb.cost(ob))
                } else if node == eb.v {
                    Some(eb.cost(eb.len as f64 - ob))
                } else {
                    None
                }
            };
            let mut best: Option<(f64, u32)> = None;
            while let Some(Open(f, node)) = heap.pop() {
                if best.is_some_and(|(c, _)| f >= c + 1e-9) {
                    break;
                }
                let gn = g[node as usize];
                if f > gn + h(node) + 1e-9 {
                    continue;
                }
                if let Some(extra) = finish(node) {
                    if best.is_none_or(|(c, _)| gn + extra < c) {
                        best = Some((gn + extra, node));
                    }
                }
                for &(m, e) in &self.adj[node as usize] {
                    let edge = &self.edges[e as usize];
                    let c = gn + edge.cost(edge.len as f64);
                    if c < g[m as usize] {
                        g[m as usize] = c;
                        came[m as usize] = Some((node, e));
                        heap.push(Open(c + h(m), m));
                    }
                }
            }
            let Some((_, end)) = best else { return Route::straight(from, to) };
            // Walk back to one of a's end nodes.
            let mut chain = Vec::new();
            let mut node = end;
            while let Some((prev, e)) = came[node as usize] {
                chain.push((prev, node, e));
                node = prev;
            }
            chain.reverse();
            let start = node;
            road = self.partial(&a, start == ea.u);
            road_m = if start == ea.u { oa } else { ea.len as f64 - oa };
            road_secs = ea.cost(road_m);
            for (p, q, e) in chain {
                let edge = &self.edges[e as usize];
                let pts: Vec<Pt> = if edge.u == p && edge.v == q { edge.points.clone() } else { edge.points.iter().rev().copied().collect() };
                road.extend(pts.into_iter().skip(1));
                road_m += edge.len as f64;
                road_secs += edge.cost(edge.len as f64);
            }
            let mut tail = self.partial(&b, end == eb.u);
            tail.reverse();
            road.extend(tail.into_iter().skip(1));
            let last = if end == eb.u { ob } else { eb.len as f64 - ob };
            road_m += last;
            road_secs += eb.cost(last);
        }
        let mut points = vec![from];
        points.append(&mut road);
        points.push(to);
        Route { points, metres: road_m + a.dist + b.dist, seconds: road_secs + (a.dist + b.dist) / OFFROAD_SPEED, on_roads: true }
    }
}

struct Reader<'a> {
    d: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8]> {
        let s = self.d.get(self.pos..self.pos + n).context("roads.bin: truncated")?;
        self.pos += n;
        Ok(s)
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into()?))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
    }
    fn f32(&mut self) -> Result<f32> {
        Ok(f32::from_le_bytes(self.take(4)?.try_into()?))
    }
    fn coord(&mut self) -> Result<f32> {
        let v = self.f32()?;
        if !(-0.1..=1.1).contains(&v) {
            bail!("roads.bin: coordinate out of range");
        }
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(format_distance(847.0), "850 m");
        assert_eq!(format_distance(1234.0), "1,2 km");
        assert_eq!(format_duration(30.0), "1 min");
        assert_eq!(format_duration(3900.0), "1 h 05 min");
    }

    /// Needs the real data: SCUM_MINIMAP_DATA=... cargo test -- --ignored
    #[test]
    #[ignore]
    fn routes_on_real_roads() {
        let dir = std::path::PathBuf::from(std::env::var("SCUM_MINIMAP_DATA").unwrap());
        let roads = Roads::load(&dir).unwrap();
        // Marof (C3) to Krsko City (C0).
        let (from, to) = ((0.277, 0.267), (0.94, 0.37));
        let t = std::time::Instant::now();
        let r = roads.route(from, to);
        eprintln!("route {} points, {:.0} m, {:.0} s, roads {} in {:?}", r.points.len(), r.metres, r.seconds, r.on_roads, t.elapsed());
        assert!(r.on_roads);
        assert!(r.metres > metres(from, to) && r.metres < 3.0 * metres(from, to));
        // The polyline is continuous: no jump longer than 600 m.
        assert!(r.points.windows(2).skip(1).take(r.points.len() - 3).all(|w| metres(w[0], w[1]) < 600.0));
    }
}
