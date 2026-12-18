//! Via-in-pad BGA fanout, ball-field webbing and power-rail regions: the
//! copper an HDI board needs under its fine-pitch BGAs *before* routing.
//!
//! Ported from rose's per-board `fanout.py` (brain, kore) so the logic lives
//! in one place. Three stages, all deterministic:
//!
//! 1. **Ball vias.** Every used ball of each listed BGA gets a microvia in its
//!    pad: GND balls drop to the GND plane layer, plane-rail balls to their
//!    rail's region layer, and signal balls either drop to a signal layer or
//!    (with no signal layer) are left to the router's `--escape`.
//! 2. **Ball-field webbing.** At 0.4–0.65 mm pitch a via in every ball leaves
//!    the plane no copper between foreign vias, so the plane under the field
//!    breaks into islands. Each net's ball vias are joined on its plane layer
//!    by a Kruskal spanning tree of short links that pass no foreign via.
//! 3. **Rail regions.** Every plane rail (and each declared board rail) gets
//!    a region on its layer: a nearest-pad (Voronoi) partition on a grid,
//!    stray patches joined to the main one by a 0-1 BFS corridor, emitted as
//!    prioritised rectangle pours (smaller rail = higher priority).
//!
//! The only per-board inputs are in [`FanoutSpec`]: which BGAs, the via size,
//! the GND / signal / power layers and the rail → layer map.

use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use vcad_ir::ecad::{
    CopperSource, Pcb, PcbLayer, ThermalReliefStyle, Trace, Via, Zone, ZoneFillType,
};
use vcad_ir::Vec2;

use crate::geometry::pad_world_position;

/// What to fan out and where each class of ball goes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FanoutSpec {
    /// Reference designators of the BGAs to fan out (e.g. `U_SOC`).
    pub components: Vec<String>,
    /// Ball via `[diameter, drill]` in mm.
    #[serde(default = "default_via")]
    pub via: (f64, f64),
    /// Ground net name.
    #[serde(default = "default_gnd")]
    pub gnd_net: String,
    /// Layer GND balls drop to (the plane under the field).
    pub gnd_layer: PcbLayer,
    /// Layer signal balls drop to. `None`: signal balls get no via and are
    /// left to the router's multi-layer escape.
    #[serde(default)]
    pub signal_layer: Option<PcbLayer>,
    /// Rails that get a plane region (high-current). A trailing `*` matches
    /// a prefix. Everything else on a ball is treated as a signal.
    pub plane_rails: Vec<String>,
    /// Region layer for plane rails not in `rail_layers`.
    pub power_layer: PcbLayer,
    /// Per-rail region layer overrides.
    #[serde(default)]
    pub rail_layers: BTreeMap<String, PcbLayer>,
    /// Board-level rails (no BGA balls) that also get a region.
    #[serde(default)]
    pub board_rails: Vec<String>,
    /// Region layer for `board_rails` (default: `power_layer`).
    #[serde(default)]
    pub board_rail_layer: Option<PcbLayer>,
    /// Webbing link width (mm).
    #[serde(default = "default_web_width")]
    pub web_width: f64,
    /// Longest webbing link (mm): covers the SoC's 0.4 mm and the DRAMs'
    /// 0.8 x 0.65 mm pitch, diagonals included.
    #[serde(default = "default_web_max")]
    pub web_max: f64,
    /// A link must pass every foreign via centre by at least this (mm).
    #[serde(default = "default_web_clear")]
    pub web_clear: f64,
    /// Region grid pitch (mm): one cell per fine ball pitch.
    #[serde(default = "default_step")]
    pub region_step: f64,
    /// Region rect overhang per side (mm), so same-rail rects overlap.
    #[serde(default = "default_over")]
    pub region_overhang: f64,
    /// Margin around a rail's pads for its bounding box (mm).
    #[serde(default = "default_margin")]
    pub region_margin: f64,
    /// Skip the ball-field webbing.
    #[serde(default)]
    pub no_web: bool,
    /// Skip the rail regions.
    #[serde(default)]
    pub no_regions: bool,
}

fn default_via() -> (f64, f64) {
    (0.25, 0.10)
}
fn default_gnd() -> String {
    "GND".into()
}
fn default_web_width() -> f64 {
    0.1
}
fn default_web_max() -> f64 {
    1.05
}
fn default_web_clear() -> f64 {
    0.27
}
fn default_step() -> f64 {
    0.4
}
fn default_over() -> f64 {
    0.05
}
fn default_margin() -> f64 {
    0.8
}

impl FanoutSpec {
    /// True when `net` is a plane rail.
    pub fn is_plane_rail(&self, net: &str) -> bool {
        self.plane_rails.iter().any(|p| match p.strip_suffix('*') {
            Some(prefix) => net.starts_with(prefix),
            None => p == net,
        })
    }

    fn is_board_rail(&self, net: &str) -> bool {
        self.board_rails.iter().any(|r| r == net)
    }

    /// The region layer a rail lands on.
    pub fn rail_layer(&self, net: &str) -> PcbLayer {
        if let Some(l) = self.rail_layers.get(net) {
            return *l;
        }
        if self.is_board_rail(net) {
            return self.board_rail_layer.unwrap_or(self.power_layer);
        }
        self.power_layer
    }
}

/// Per-layer region summary.
#[derive(Debug, Clone, Default, Serialize)]
pub struct LayerRegions {
    /// Rails on this layer.
    pub rails: usize,
    /// Stray patches joined by a corridor.
    pub joined: usize,
    /// Rails still in more than one patch, with their patch count.
    pub still_split: BTreeMap<String, usize>,
}

/// The copper a fanout adds, and its account.
#[derive(Debug, Clone, Default)]
pub struct FanoutPlan {
    /// Ball vias.
    pub vias: Vec<Via>,
    /// Webbing links.
    pub traces: Vec<Trace>,
    /// Rail region pours.
    pub zones: Vec<Zone>,
    /// Signal balls given a via.
    pub signal: usize,
    /// Signal balls left to the escape (no signal layer).
    pub signal_left: usize,
    /// GND ball vias.
    pub gnd: usize,
    /// Power ball vias.
    pub power: usize,
    /// Balls that already had a same-net via (not duplicated).
    pub existing: usize,
    /// Listed components not on the board.
    pub missing: Vec<String>,
    /// Region summary per layer.
    pub layers: BTreeMap<PcbLayer, LayerRegions>,
}

impl FanoutPlan {
    /// Add the plan's copper to the board.
    pub fn apply(&self, pcb: &mut Pcb) {
        pcb.vias.extend(self.vias.iter().cloned());
        pcb.traces.extend(self.traces.iter().cloned());
        pcb.zones.extend(self.zones.iter().cloned());
    }

    /// The plan as a loon block (`EcadViaSpan` / `EcadTrace` / `EcadPourRect`),
    /// the form rose's `fanout.py` wrote into the board.
    pub fn to_loon(&self) -> String {
        let name = |l: PcbLayer| kicad_name(l);
        let mut s = String::from(";; ---- fanout (vcad fanout)\n");
        for v in &self.vias {
            s += &format!(
                "[EcadViaSpan {:.4} {:.4} {} {} \"{}\" \"{}\" \"{}\"]\n",
                v.position.x,
                v.position.y,
                v.diameter,
                v.drill,
                v.net,
                name(v.start_layer),
                name(v.end_layer)
            );
        }
        for z in &self.zones {
            let (lo, hi) = bbox(&z.outline);
            s += &format!(
                "[EcadPourRect \"{}\" \"{}\" {:.2} {:.2} {:.2} {:.2} {}.0]\n",
                z.net,
                name(z.layer),
                lo.x,
                lo.y,
                hi.x,
                hi.y,
                z.priority
            );
        }
        for t in &self.traces {
            s += &format!(
                "[EcadTrace {:.4} {:.4} {:.4} {:.4} {} \"{}\" \"{}\"]\n",
                t.start.x,
                t.start.y,
                t.end.x,
                t.end.y,
                t.width,
                name(t.layer),
                t.net
            );
        }
        s + ";; ---- end fanout\n"
    }
}

fn kicad_name(l: PcbLayer) -> String {
    let s = serde_json::to_string(&l).unwrap_or_default();
    let s = s.trim_matches('"');
    // "In3Cu" -> "In3.Cu", "FCu" -> "F.Cu"
    match s.strip_suffix("Cu") {
        Some(p) => format!("{p}.Cu"),
        None => s.to_string(),
    }
}

fn bbox(pts: &[Vec2]) -> (Vec2, Vec2) {
    let mut lo = Vec2::new(f64::INFINITY, f64::INFINITY);
    let mut hi = Vec2::new(f64::NEG_INFINITY, f64::NEG_INFINITY);
    for p in pts {
        lo.x = lo.x.min(p.x);
        lo.y = lo.y.min(p.y);
        hi.x = hi.x.max(p.x);
        hi.y = hi.y.max(p.y);
    }
    (lo, hi)
}

/// `v` as written to 4 decimals and read back: the exact double a loon
/// block carries, so a plan and its loon form agree bit for bit.
fn snap4(v: f64) -> f64 {
    format!("{v:.4}").parse().unwrap_or(v)
}

fn usable(net: &Option<String>) -> Option<&str> {
    net.as_deref()
        .filter(|n| !n.is_empty() && !n.starts_with("~nc~"))
}

/// Plan the fanout of `spec.components` on `pcb`. Pure: the board is not
/// changed (see [`FanoutPlan::apply`]).
pub fn plan(pcb: &Pcb, spec: &FanoutSpec) -> FanoutPlan {
    let mut out = FanoutPlan::default();
    let copper: Vec<PcbLayer> = pcb
        .stackup
        .layers
        .iter()
        .map(|l| l.layer)
        .filter(|l| l.is_copper())
        .collect();
    let back = copper.last().copied().unwrap_or(PcbLayer::BCu);
    let via_at = |p: Vec2, net: &str, from: PcbLayer, to: PcbLayer| Via {
        via_type: None,
        position: Vec2::new(snap4(p.x), snap4(p.y)),
        diameter: spec.via.0,
        drill: spec.via.1,
        start_layer: from,
        end_layer: to,
        net: net.to_string(),
        source: Some(CopperSource::Manual),
    };
    // a ball already has its via only if a same-net via there reaches the
    // ball's own layer: a decap via dropped from the far side onto the same
    // spot does not connect the ball
    let has_via = |p: Vec2, net: &str, ball: PcbLayer| {
        pcb.vias.iter().any(|v| {
            v.net == net
                && (v.position.x - p.x).hypot(v.position.y - p.y) < 0.05
                && ball.spanned_by(v.start_layer, v.end_layer)
        })
    };

    // ---- 1. ball vias -----------------------------------------------------
    // web points per net, in first-seen order (power nets, then GND)
    let mut web_order: Vec<String> = Vec::new();
    let mut web: HashMap<String, Vec<Vec2>> = HashMap::new();
    let mut gnd_pts: Vec<Vec2> = Vec::new();
    for reference in &spec.components {
        let Some(f) = pcb.footprints.iter().find(|f| &f.reference == reference) else {
            out.missing.push(reference.clone());
            continue;
        };
        let top = if f.front { copper[0] } else { back };
        // one ball per pad number (sorted, as the pins of a part)
        let mut seen = HashSet::new();
        let mut pads: Vec<_> = f
            .pads
            .iter()
            .filter(|p| p.layers.iter().any(|l| l.is_copper()))
            .filter_map(|p| usable(&p.net).map(|n| (p, n)))
            .filter(|(p, _)| seen.insert(p.number.clone()))
            .collect();
        pads.sort_by(|a, b| a.0.number.cmp(&b.0.number));
        for (p, net) in pads {
            let at = pad_world_position(f, p);
            let (kind, to) = if net == spec.gnd_net {
                (0, spec.gnd_layer)
            } else if spec.is_plane_rail(net) {
                (1, spec.rail_layer(net))
            } else if let Some(l) = spec.signal_layer {
                (2, l)
            } else {
                out.signal_left += 1;
                continue;
            };
            let v = via_at(at, net, top, to);
            match kind {
                0 => {
                    out.gnd += 1;
                    gnd_pts.push(v.position);
                }
                1 => {
                    out.power += 1;
                    if !web.contains_key(net) {
                        web_order.push(net.to_string());
                    }
                    // the ball centre, unsnapped (as fanout.py's web)
                    web.entry(net.to_string()).or_default().push(at);
                }
                _ => out.signal += 1,
            }
            if has_via(at, net, top) {
                out.existing += 1;
            } else {
                out.vias.push(v);
            }
        }
    }
    if !gnd_pts.is_empty() {
        web_order.push(spec.gnd_net.clone());
        web.insert(spec.gnd_net.clone(), gnd_pts);
    }

    // ---- 2. ball-field webbing --------------------------------------------
    if !spec.no_web {
        for net in &web_order {
            let layer = if *net == spec.gnd_net {
                spec.gnd_layer
            } else {
                spec.rail_layer(net)
            };
            // every ball via (as fanout.py), plus board vias through this layer
            let foreign: Vec<(Vec2, &str)> = out
                .vias
                .iter()
                .chain(
                    pcb.vias
                        .iter()
                        .filter(|v| layer.spanned_by(v.start_layer, v.end_layer)),
                )
                .map(|v| (v.position, v.net.as_str()))
                .collect();
            for (a, b) in web_links(&web[net], net, &foreign, spec.web_max, spec.web_clear) {
                let (a, b) = (
                    Vec2::new(snap4(a.x), snap4(a.y)),
                    Vec2::new(snap4(b.x), snap4(b.y)),
                );
                let dup = pcb.traces.iter().any(|t| {
                    t.net == *net
                        && t.layer == layer
                        && ((t.start == a && t.end == b) || (t.start == b && t.end == a))
                });
                if !dup {
                    out.traces.push(Trace {
                        start: a,
                        end: b,
                        width: spec.web_width,
                        layer,
                        net: net.clone(),
                        source: Some(CopperSource::Manual),
                    });
                }
            }
        }
    }

    // ---- 3. rail regions --------------------------------------------------
    if !spec.no_regions {
        rail_regions(pcb, spec, &mut out);
    }
    out
}

/// Kruskal spanning forest of short same-net links that clear every foreign
/// via by `clear`. Links shortest-first; ties by point index.
pub fn web_links(
    pts: &[Vec2],
    net: &str,
    foreign: &[(Vec2, &str)],
    max_len: f64,
    clear: f64,
) -> Vec<(Vec2, Vec2)> {
    let mut parent: Vec<usize> = (0..pts.len()).collect();
    fn find(p: &mut [usize], mut i: usize) -> usize {
        while p[i] != i {
            p[i] = p[p[i]];
            i = p[i];
        }
        i
    }
    let cell = |v: f64| v.trunc() as i64;
    let mut bucket: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    for (k, p) in pts.iter().enumerate() {
        bucket.entry((cell(p.x), cell(p.y))).or_default().push(k);
    }
    let mut edges: Vec<(f64, usize, usize)> = Vec::new();
    for (k, p) in pts.iter().enumerate() {
        for gx in cell(p.x) - 1..=cell(p.x) + 1 {
            for gy in cell(p.y) - 1..=cell(p.y) + 1 {
                for &m in bucket.get(&(gx, gy)).into_iter().flatten() {
                    if m > k {
                        let d = (pts[m].x - p.x).hypot(pts[m].y - p.y);
                        if d > 1e-6 && d <= max_len {
                            edges.push((d, k, m));
                        }
                    }
                }
            }
        }
    }
    edges.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    let clear_of_foreign = |a: Vec2, b: Vec2| {
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        let l2 = dx * dx + dy * dy;
        let mid = Vec2::new((a.x + b.x) / 2.0, (a.y + b.y) / 2.0);
        foreign.iter().all(|(p, n)| {
            if *n == net || (p.x - mid.x).abs() > 0.8 || (p.y - mid.y).abs() > 0.8 {
                return true;
            }
            let t = (((p.x - a.x) * dx + (p.y - a.y) * dy) / l2).clamp(0.0, 1.0);
            (a.x + t * dx - p.x).hypot(a.y + t * dy - p.y) >= clear
        })
    };
    let mut links = Vec::new();
    for (_, k, m) in edges {
        let (rk, rm) = (find(&mut parent, k), find(&mut parent, m));
        if rk != rm && clear_of_foreign(pts[k], pts[m]) {
            parent[rk] = rm;
            links.push((pts[k], pts[m]));
        }
    }
    links
}

type Cell = (usize, usize);

/// 4-connected patches of `net` on the grid, largest first.
fn components(grid: &[Vec<Option<usize>>], net: usize) -> Vec<Vec<Cell>> {
    let (ny, nx) = (grid.len(), grid.first().map_or(0, |r| r.len()));
    let mut seen = vec![vec![false; nx]; ny];
    let mut out: Vec<Vec<Cell>> = Vec::new();
    for j in 0..ny {
        for i in 0..nx {
            if grid[j][i] != Some(net) || seen[j][i] {
                continue;
            }
            seen[j][i] = true;
            let (mut stack, mut comp) = (vec![(i, j)], Vec::new());
            while let Some((a, b)) = stack.pop() {
                comp.push((a, b));
                for (da, db) in [(1i64, 0i64), (-1, 0), (0, 1), (0, -1)] {
                    let (qa, qb) = (a as i64 + da, b as i64 + db);
                    if qa < 0 || qb < 0 || qa >= nx as i64 || qb >= ny as i64 {
                        continue;
                    }
                    let (qa, qb) = (qa as usize, qb as usize);
                    if !seen[qb][qa] && grid[qb][qa] == Some(net) {
                        seen[qb][qa] = true;
                        stack.push((qa, qb));
                    }
                }
            }
            out.push(comp);
        }
    }
    out.sort_by_key(|c| std::cmp::Reverse(c.len()));
    out
}

fn rail_regions(pcb: &Pcb, spec: &FanoutSpec, out: &mut FanoutPlan) {
    // every pad of every rail, board-wide (balls, decoupling, the regulator)
    let mut rail_order: Vec<String> = Vec::new();
    let mut rails: HashMap<String, Vec<Vec2>> = HashMap::new();
    for f in &pcb.footprints {
        let mut seen = HashSet::new();
        for p in &f.pads {
            let Some(net) = usable(&p.net) else { continue };
            if !(spec.is_plane_rail(net) || spec.is_board_rail(net)) || !seen.insert(&p.number) {
                continue;
            }
            if !rails.contains_key(net) {
                rail_order.push(net.to_string());
            }
            rails
                .entry(net.to_string())
                .or_default()
                .push(pad_world_position(f, p));
        }
    }
    let m = spec.region_margin;
    // (area, net, box); largest first, ties by name (descending, as Python)
    let mut boxes: Vec<(f64, String, [f64; 4])> = rail_order
        .iter()
        .filter(|n| rails[*n].len() >= 2)
        .map(|n| {
            let (lo, hi) = bbox(&rails[n]);
            let b = [lo.x - m, lo.y - m, hi.x + m, hi.y + m];
            ((b[2] - b[0]) * (b[3] - b[1]), n.clone(), b)
        })
        .collect();
    boxes.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| {
                b.2.iter()
                    .zip(&a.2)
                    .map(|(x, y)| x.total_cmp(y))
                    .find(|o| o.is_ne())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    // smallest box = highest priority
    let n_boxes = boxes.len();
    let prio: HashMap<&str, u32> = boxes
        .iter()
        .enumerate()
        .map(|(k, (_, n, _))| (n.as_str(), (k + 1) as u32))
        .collect();
    debug_assert!(prio.values().all(|&p| p as usize <= n_boxes));

    let mut by_layer: BTreeMap<PcbLayer, Vec<(String, [f64; 4])>> = BTreeMap::new();
    for (_, net, b) in &boxes {
        by_layer
            .entry(spec.rail_layer(net))
            .or_default()
            .push((net.clone(), *b));
    }
    let (step, over) = (spec.region_step, spec.region_overhang);
    let clearance = pcb.rules.default_rules.clearance.max(0.2);
    for (layer, members) in &by_layer {
        let x0 = members.iter().map(|m| m.1[0]).fold(f64::INFINITY, f64::min);
        let y0 = members.iter().map(|m| m.1[1]).fold(f64::INFINITY, f64::min);
        let x1 = members
            .iter()
            .map(|m| m.1[2])
            .fold(f64::NEG_INFINITY, f64::max);
        let y1 = members
            .iter()
            .map(|m| m.1[3])
            .fold(f64::NEG_INFINITY, f64::max);
        let nx = ((x1 - x0) / step) as usize + 1;
        let ny = ((y1 - y0) / step) as usize + 1;
        // member index per pad
        let pads: Vec<(Vec2, usize)> = members
            .iter()
            .enumerate()
            .flat_map(|(k, (net, _))| rails[net].iter().map(move |p| (*p, k)))
            .collect();
        let mut grid: Vec<Vec<Option<usize>>> = vec![vec![None; nx]; ny];
        for (j, row) in grid.iter_mut().enumerate() {
            let cy = y0 + (j as f64 + 0.5) * step;
            for (i, cell) in row.iter_mut().enumerate() {
                let cx = x0 + (i as f64 + 0.5) * step;
                let mut best = f64::INFINITY;
                for (p, k) in &pads {
                    let b = &members[*k].1;
                    if !(b[0] <= cx && cx <= b[2] && b[1] <= cy && cy <= b[3]) {
                        continue; // never outside the rail's own box
                    }
                    let d = (p.x - cx).powi(2) + (p.y - cy).powi(2);
                    if d < best {
                        best = d;
                        *cell = Some(*k);
                    }
                }
            }
        }
        // Join each rail's stray patches to its biggest by the corridor that
        // crosses the fewest foreign cells; smallest rails first, 4 passes.
        let mut order: Vec<usize> = (0..members.len()).collect();
        order.sort_by_key(|&k| std::cmp::Reverse(rails[&members[k].0].len()));
        let mut joined = 0;
        for _ in 0..4 {
            for &k in &order {
                let cs = components(&grid, k);
                for stray in cs.iter().skip(1) {
                    let main: HashSet<Cell> = components(&grid, k)
                        .into_iter()
                        .next()
                        .unwrap_or_default()
                        .into_iter()
                        .collect();
                    if stray.iter().any(|c| main.contains(c)) {
                        continue;
                    }
                    if let Some(path) = corridor(&grid, k, stray, &main) {
                        for (i, j) in path {
                            grid[j][i] = Some(k);
                        }
                    }
                    joined += 1;
                }
            }
        }
        let still_split: BTreeMap<String, usize> = (0..members.len())
            .filter_map(|k| {
                let n = components(&grid, k).len();
                (n > 1).then(|| (members[k].0.clone(), n))
            })
            .collect();
        out.layers.insert(
            *layer,
            LayerRegions {
                rails: members.len(),
                joined,
                still_split,
            },
        );
        // row runs -> rects (a run merges with the identical run below it)
        let q = |v: f64| format!("{v:.2}").parse().unwrap_or(v);
        let mut emit = |k: usize, i0: usize, i1: usize, j0: usize, j1: usize| {
            let (ax, ay) = (
                q(x0 + i0 as f64 * step - over),
                q(y0 + j0 as f64 * step - over),
            );
            let (bx, by) = (
                q(x0 + (i1 + 1) as f64 * step + over),
                q(y0 + (j1 + 1) as f64 * step + over),
            );
            let net = &members[k].0;
            out.zones.push(Zone {
                outline: vec![
                    Vec2::new(ax, ay),
                    Vec2::new(bx, ay),
                    Vec2::new(bx, by),
                    Vec2::new(ax, by),
                ],
                holes: vec![],
                net: net.clone(),
                layer: *layer,
                clearance,
                min_area: 0.5,
                fill_type: ZoneFillType::Solid,
                thermal_relief: ThermalReliefStyle::Direct,
                thermal_gap: None,
                thermal_spoke_width: None,
                priority: prio[net.as_str()],
            });
        };
        let mut open: Vec<((usize, usize, usize), usize)> = Vec::new();
        for j in 0..=ny {
            let mut runs: Vec<(usize, usize, usize)> = Vec::new();
            if let Some(row) = grid.get(j) {
                let mut i = 0;
                while i < nx {
                    let c = row[i];
                    let mut e = i;
                    while e + 1 < nx && row[e + 1] == c {
                        e += 1;
                    }
                    if let Some(k) = c {
                        runs.push((i, e, k));
                    }
                    i = e + 1;
                }
            }
            let mut next = Vec::new();
            for (key, j0) in open {
                if runs.contains(&key) {
                    next.push((key, j0));
                } else {
                    emit(key.2, key.0, key.1, j0, j - 1);
                }
            }
            for key in runs {
                if !next.iter().any(|(k, _)| *k == key) {
                    next.push((key, j));
                }
            }
            open = next;
        }
    }
}

/// 0-1 BFS (weights 0 own / 1 empty / 4 foreign) from a stray patch to the
/// main patch; the cells to claim, or `None` when unreachable.
fn corridor(
    grid: &[Vec<Option<usize>>],
    k: usize,
    stray: &[Cell],
    main: &HashSet<Cell>,
) -> Option<Vec<Cell>> {
    let (ny, nx) = (grid.len(), grid[0].len());
    let mut dist: HashMap<Cell, u32> = stray.iter().map(|c| (*c, 0)).collect();
    let mut prev: HashMap<Cell, Cell> = HashMap::new();
    // min-heap on (dist, cell) - cell order breaks ties like Python's heapq
    let mut pq: BinaryHeap<std::cmp::Reverse<(u32, Cell)>> =
        stray.iter().map(|c| std::cmp::Reverse((0, *c))).collect();
    let mut end = None;
    while let Some(std::cmp::Reverse((d, c))) = pq.pop() {
        if main.contains(&c) {
            end = Some(c);
            break;
        }
        if d > *dist.get(&c).unwrap_or(&u32::MAX) {
            continue;
        }
        for (da, db) in [(1i64, 0i64), (-1, 0), (0, 1), (0, -1)] {
            let (qa, qb) = (c.0 as i64 + da, c.1 as i64 + db);
            if qa < 0 || qb < 0 || qa >= nx as i64 || qb >= ny as i64 {
                continue;
            }
            let q = (qa as usize, qb as usize);
            let w = match grid[q.1][q.0] {
                Some(g) if g == k => 0,
                None => 1,
                Some(_) => 4,
            };
            if d + w < *dist.get(&q).unwrap_or(&u32::MAX) {
                dist.insert(q, d + w);
                prev.insert(q, c);
                pq.push(std::cmp::Reverse((d + w, q)));
            }
        }
    }
    let mut c = end?;
    let mut path = vec![c];
    while let Some(p) = prev.get(&c) {
        c = *p;
        path.push(c);
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vcad_ir::ecad::*;

    fn ball(n: &str, x: f64, y: f64, net: &str) -> Pad {
        Pad {
            number: n.into(),
            pad_type: PadType::SMD,
            shape: PadShape::Circle { diameter: 0.25 },
            position: Vec2::new(x, y),
            rotation: 0.0,
            drill: None,
            net: Some(net.into()),
            layers: vec![PcbLayer::FCu],
        }
    }

    fn copper(l: PcbLayer) -> StackupLayer {
        StackupLayer {
            role: None,
            role_inferred: false,
            layer: l,
            copper_thickness: Some(0.035),
            dielectric_thickness: Some(0.1),
            dielectric_er: Some(4.5),
            material: None,
        }
    }

    fn board(pads: Vec<Pad>) -> Pcb {
        Pcb {
            outline: BoardOutline {
                vertices: vec![
                    Vec2::new(0.0, 0.0),
                    Vec2::new(30.0, 0.0),
                    Vec2::new(30.0, 30.0),
                    Vec2::new(0.0, 30.0),
                ],
                cutouts: vec![],
                thickness: 1.6,
            },
            stackup: LayerStackup {
                layers: [
                    PcbLayer::FCu,
                    PcbLayer::In1Cu,
                    PcbLayer::In2Cu,
                    PcbLayer::BCu,
                ]
                .into_iter()
                .map(copper)
                .collect(),
            },
            nets: vec![],
            rules: DesignRules {
                allow_stacked_microvias: true,
                inferred_floors: Vec::new(),
                rule_areas: Vec::new(),
                min_microvia_drill: 0.1,
                min_microvia_diameter: 0.2,
                default_rules: NetClassRules {
                    neck_width: None,
                    neck_length: None,
                    name: "Default".into(),
                    trace_width: 0.1,
                    clearance: 0.1,
                    via_diameter: 0.4,
                    via_drill: 0.2,
                    diff_pair_gap: None,
                    diff_pair_width: None,
                    target_impedance: None,
                    target_diff_impedance: None,
                },
                class_rules: vec![],
                net_class_assignments: Default::default(),
                edge_clearance: 0.5,
                hole_to_hole: 0.5,
                min_annular_ring: 0.15,
                min_drill: 0.2,
            },
            footprints: vec![Footprint {
                reference: "U1".into(),
                value: "bga".into(),
                footprint_name: "BGA".into(),
                position: Vec2::new(10.0, 10.0),
                rotation: 0.0,
                front: true,
                pads,
                graphics: vec![],
                model_3d: None,
                properties: Default::default(),
            }],
            traces: vec![],
            trace_arcs: vec![],
            vias: vec![],
            zones: vec![],
            keepouts: vec![],
            net_ties: vec![],
        }
    }

    fn spec() -> FanoutSpec {
        serde_json::from_str(
            r#"{"components":["U1"],"gnd_layer":"In1.Cu","power_layer":"In2.Cu",
                "plane_rails":["VDD_*"],"signal_layer":"B.Cu"}"#,
        )
        .unwrap()
    }

    #[test]
    fn balls_drop_by_class() {
        let pcb = board(vec![
            ball("A1", 0.0, 0.0, "GND"),
            ball("A2", 0.4, 0.0, "VDD_CPU"),
            ball("A3", 0.8, 0.0, "SIG"),
        ]);
        let p = plan(&pcb, &spec());
        assert_eq!((p.gnd, p.power, p.signal), (1, 1, 1));
        let to = |n: &str| p.vias.iter().find(|v| v.net == n).unwrap().end_layer;
        assert_eq!(to("GND"), PcbLayer::In1Cu);
        assert_eq!(to("VDD_CPU"), PcbLayer::In2Cu);
        assert_eq!(to("SIG"), PcbLayer::BCu);
        assert!(p.vias.iter().all(|v| v.start_layer == PcbLayer::FCu));
    }

    #[test]
    fn escape_mode_leaves_signals() {
        let pcb = board(vec![ball("A1", 0.0, 0.0, "SIG")]);
        let mut s = spec();
        s.signal_layer = None;
        let p = plan(&pcb, &s);
        assert_eq!((p.signal, p.signal_left, p.vias.len()), (0, 1, 0));
    }

    #[test]
    fn far_side_via_does_not_count_as_ball_via() {
        let mut pcb = board(vec![ball("A1", 0.0, 0.0, "GND")]);
        pcb.vias.push(Via {
            position: Vec2::new(0.0, 0.0),
            diameter: 0.25,
            drill: 0.1,
            start_layer: PcbLayer::BCu,
            end_layer: PcbLayer::In2Cu,
            net: "GND".into(),
            via_type: None,
            source: Some(CopperSource::Manual),
        });
        let p = plan(&pcb, &spec());
        assert_eq!((p.existing, p.vias.len()), (0, 1));
        assert_eq!(p.vias[0].start_layer, PcbLayer::FCu);
    }

    #[test]
    fn rerun_does_not_duplicate_vias() {
        let mut pcb = board(vec![
            ball("A1", 0.0, 0.0, "GND"),
            ball("A2", 0.4, 0.0, "GND"),
        ]);
        let s = spec();
        let first = plan(&pcb, &s);
        first.apply(&mut pcb);
        let again = plan(&pcb, &s);
        assert_eq!(again.existing, 2);
        assert!(again.vias.is_empty() && again.traces.is_empty());
    }

    /// A 4x4 field of GND with one foreign ball in the middle: the web is a
    /// spanning tree (n-1 links) and no link passes the foreign via.
    #[test]
    fn web_spans_and_skirts_foreign() {
        let mut pads = Vec::new();
        for r in 0..4 {
            for c in 0..4 {
                let net = if (r, c) == (1, 1) { "SIG" } else { "GND" };
                pads.push(ball(
                    &format!("{r}{c}"),
                    c as f64 * 0.4,
                    r as f64 * 0.4,
                    net,
                ));
            }
        }
        let pcb = board(pads);
        let p = plan(&pcb, &spec());
        let web: Vec<_> = p.traces.iter().filter(|t| t.net == "GND").collect();
        assert_eq!(web.len(), 14, "15 GND balls -> 14 links");
        let sig = p.vias.iter().find(|v| v.net == "SIG").unwrap().position;
        for t in web {
            assert_eq!(t.layer, PcbLayer::In1Cu);
            let (a, b) = (t.start, t.end);
            let (dx, dy) = (b.x - a.x, b.y - a.y);
            let u =
                (((sig.x - a.x) * dx + (sig.y - a.y) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
            assert!((a.x + u * dx - sig.x).hypot(a.y + u * dy - sig.y) >= 0.27);
        }
    }

    /// Two rails interleaved in a field: each gets regions on its layer, the
    /// smaller rail the higher priority, and every pad lies in its own rail's
    /// region.
    #[test]
    fn regions_cover_every_pad() {
        let mut pads = Vec::new();
        for r in 0..6 {
            for c in 0..6 {
                let net = if c < 2 { "VDD_A" } else { "VDD_B" };
                pads.push(ball(
                    &format!("{r}{c}"),
                    c as f64 * 0.4,
                    r as f64 * 0.4,
                    net,
                ));
            }
        }
        let pcb = board(pads);
        let p = plan(&pcb, &spec());
        assert!(p.zones.iter().all(|z| z.layer == PcbLayer::In2Cu));
        let pr = |n: &str| p.zones.iter().find(|z| z.net == n).unwrap().priority;
        assert!(pr("VDD_A") > pr("VDD_B"), "smaller rail wins overlaps");
        let f = &pcb.footprints[0];
        for pad in &f.pads {
            let at = pad_world_position(f, pad);
            let net = pad.net.as_deref().unwrap();
            assert!(
                p.zones.iter().any(|z| {
                    let (lo, hi) = bbox(&z.outline);
                    z.net == net && lo.x <= at.x && at.x <= hi.x && lo.y <= at.y && at.y <= hi.y
                }),
                "{net} pad at {at:?} outside its region"
            );
        }
        assert!(p.layers[&PcbLayer::In2Cu].still_split.is_empty());
    }

    /// A rail split by another rail's field gets a corridor back to its
    /// main patch.
    #[test]
    fn stray_patch_is_joined() {
        // VDD_A at both ends of a row, VDD_B (more pads) in between
        let mut pads = vec![ball("a0", 0.0, 0.0, "VDD_A"), ball("a1", 4.0, 0.0, "VDD_A")];
        for c in 1..10 {
            for r in -2..=2 {
                pads.push(ball(
                    &format!("b{c}{r}"),
                    c as f64 * 0.4,
                    r as f64 * 0.4,
                    "VDD_B",
                ));
            }
        }
        let pcb = board(pads);
        let p = plan(&pcb, &spec());
        let l = &p.layers[&PcbLayer::In2Cu];
        assert!(l.joined >= 1);
        assert!(!l.still_split.contains_key("VDD_A"), "{:?}", l.still_split);
    }

    #[test]
    fn loon_block_round_trips_layer_names() {
        let pcb = board(vec![
            ball("A1", 0.0, 0.0, "GND"),
            ball("A2", 0.4, 0.0, "GND"),
        ]);
        let s = plan(&pcb, &spec()).to_loon();
        assert!(s.contains("\"GND\" \"F.Cu\" \"In1.Cu\"]"), "{s}");
        assert!(s.contains("0.1 \"In1.Cu\" \"GND\"]"), "{s}");
    }
}
