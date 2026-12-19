//! Differentiable DREAMPlace-style continuous placement front-end for blank-canvas
//! factory layout synthesis.
//!
//! Models machines and beacons as continuous 2D centers `(x, y)` and minimizes a smooth
//! homotopy objective via Adam:
//!   L(x, y) = L_wire (catalog flow attraction to upstream producers & train stations)
//!           + L_beacon (smooth 9x9 beacon supply coupling with Factorio sqrt(n) scaling)
//!           + L_overlap (homotopy pairwise overlap repulsion, lambda: 0.05 -> 40.0)
//!           + L_rail (exclusion around rail tracks and station boxes)
//!           + L_bound (stamp boundary walls + gentle compaction gravity)
//!
//! Runs in ~2-6 ms in pure Rust with zero hardcoded coordinates or templates, then snaps
//! continuous coordinates into `FactoryGenome` with facing-alley dock orientations and
//! emergent 1-tile direct-insertion gaps.
use std::collections::HashMap;

use rand::Rng;
use rand_chacha::ChaCha8Rng;

use super::genome::{FactoryGenome, ModuleChoice, StationKind};
use super::realize::{footprint, is_wet, Ctx};
use crate::synth::{EXTERNAL_SOLID_INPUTS, PRODUCED_SCIENCE_PACKS};

/// Continuous optimization problem built from a `FactoryGenome` and the Factorio catalog.
pub struct ContinuousProblem {
    pub width: f64,
    pub height: f64,
    pub n_machines: usize,
    pub n_beacons: usize,
    /// Effective half-extents `(hx, hy)` per node (machines first, then beacons).
    pub hx: Vec<f64>,
    pub hy: Vec<f64>,
    /// Beacon sensitivity weight per machine (speed value or base power kW).
    pub beacon_val: Vec<f64>,
    /// Beacon supply reach `(rx, ry)` from beacon center to machine center.
    pub beacon_reach: Vec<f64>,
    /// Machine-to-machine directed flow edges `(u, v, weight)`.
    pub edges: Vec<(usize, usize, f64)>,
    /// Fixed-anchor (station chest) attraction edges `(node, ax, ay, weight)`.
    pub anchors: Vec<(usize, f64, f64, f64)>,
    /// Rail and station exclusion boxes `(cx, cy, hx, hy)`.
    pub exclusions: Vec<(f64, f64, f64, f64)>,
    /// Weight on smooth beacon coupling.
    pub beta_beacon: f64,
    /// Weight on wirelength attraction.
    pub alpha_wire: f64,
    /// Weight on gentle centroid compaction.
    pub gamma_compact: f64,
}

#[inline]
fn sigmoid(z: f64) -> f64 {
    if z >= 0.0 {
        let e = (-z).exp();
        1.0 / (1.0 + e)
    } else {
        let e = z.exp();
        e / (1.0 + e)
    }
}

/// Smooth overlap repulsion between two axis-aligned boxes centered at `(x1,y1)` and `(x2,y2)`
/// with combined half-extents `(dx_req, dy_req)`. Returns `(energy, dE/dx1, dE/dy1)`.
#[inline]
fn smooth_box_repulsion(
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
    dx_req: f64,
    dy_req: f64,
    stiffness: f64,
) -> (f64, f64, f64) {
    let dx = x1 - x2;
    let dy = y1 - y2;
    let ax = (dx * dx + 0.04).sqrt();
    let ay = (dy * dy + 0.04).sqrt();
    let ox = dx_req - ax;
    let oy = dy_req - ay;
    if ox <= 0.0 || oy <= 0.0 {
        return (0.0, 0.0, 0.0);
    }
    let e = 0.5 * stiffness * ox * ox * oy * oy;
    let gx = -stiffness * ox * oy * oy * (dx / ax);
    let gy = -stiffness * ox * ox * oy * (dy / ay);
    (e, gx, gy)
}

impl ContinuousProblem {
    pub fn n_nodes(&self) -> usize {
        self.n_machines + self.n_beacons
    }

    /// Evaluate smooth objective `L(x, y)` and exact analytical gradient `(gx, gy)` at
    /// homotopy parameter `lambda_ov` (pairwise overlap stiffness).
    pub fn eval_and_grad(
        &self,
        x: &[f64],
        y: &[f64],
        lambda_ov: f64,
        gx: &mut [f64],
        gy: &mut [f64],
    ) -> f64 {
        let n = self.n_nodes();
        gx.fill(0.0);
        gy.fill(0.0);
        let mut loss = 0.0;

        // 1. Flow wirelength attraction: w * sqrt(dx^2 + dy^2 + eps).
        let eps_w = 1.0;
        for &(u, v, w) in &self.edges {
            let dx = x[u] - x[v];
            let dy = y[u] - y[v];
            let d = (dx * dx + dy * dy + eps_w).sqrt();
            let aw = self.alpha_wire * w;
            loss += aw * d;
            let fx = aw * dx / d;
            let fy = aw * dy / d;
            gx[u] += fx;
            gy[u] += fy;
            gx[v] -= fx;
            gy[v] -= fy;
        }
        for &(u, ax, ay, w) in &self.anchors {
            let dx = x[u] - ax;
            let dy = y[u] - ay;
            let d = (dx * dx + dy * dy + eps_w).sqrt();
            let aw = self.alpha_wire * w;
            loss += aw * d;
            gx[u] += aw * dx / d;
            gy[u] += aw * dy / d;
        }

        // 2. Smooth 9x9 beacon coupling with Factorio 2.1 sqrt(n) diminishing returns.
        if self.n_beacons > 0 && self.beta_beacon > 0.0 {
            let tau = 0.85;
            let eps_b = 0.25;
            for m in 0..self.n_machines {
                let pv = self.beacon_val[m];
                if pv <= 0.0 {
                    continue;
                }
                let reach = self.beacon_reach[m];
                let mut cm = 0.0;
                // First pass: accumulate soft coverage sum c_m.
                for bi in 0..self.n_beacons {
                    let b = self.n_machines + bi;
                    let dx = x[m] - x[b];
                    let dy = y[m] - y[b];
                    let ax = (dx * dx + eps_b).sqrt();
                    let ay = (dy * dy + eps_b).sqrt();
                    if ax > reach + 6.0 || ay > reach + 6.0 {
                        continue;
                    }
                    let sx = sigmoid((reach - ax) / tau);
                    let sy = sigmoid((reach - ay) / tau);
                    cm += sx * sy;
                }
                let root = (cm + 0.15).sqrt();
                loss -= self.beta_beacon * pv * root;
                let dloss_dcm = -self.beta_beacon * pv / (2.0 * root);
                // Second pass: push exact chain-rule gradients onto machine m and beacons.
                for bi in 0..self.n_beacons {
                    let b = self.n_machines + bi;
                    let dx = x[m] - x[b];
                    let dy = y[m] - y[b];
                    let ax = (dx * dx + eps_b).sqrt();
                    let ay = (dy * dy + eps_b).sqrt();
                    if ax > reach + 6.0 || ay > reach + 6.0 {
                        continue;
                    }
                    let sx = sigmoid((reach - ax) / tau);
                    let sy = sigmoid((reach - ay) / tau);
                    let dsx_ddx = sx * (1.0 - sx) * (-dx / (tau * ax));
                    let dsy_ddy = sy * (1.0 - sy) * (-dy / (tau * ay));
                    let fx = dloss_dcm * dsx_ddx * sy;
                    let fy = dloss_dcm * sx * dsy_ddy;
                    gx[m] += fx;
                    gy[m] += fy;
                    gx[b] -= fx;
                    gy[b] -= fy;
                }
            }
        }

        // 3. Homotopy pairwise overlap repulsion.
        if lambda_ov > 0.0 {
            for i in 0..n {
                for j in (i + 1)..n {
                    let dx_req = self.hx[i] + self.hx[j];
                    let dy_req = self.hy[i] + self.hy[j];
                    if (x[i] - x[j]).abs() >= dx_req || (y[i] - y[j]).abs() >= dy_req {
                        continue;
                    }
                    let (e, fx, fy) =
                        smooth_box_repulsion(x[i], y[i], x[j], y[j], dx_req, dy_req, lambda_ov);
                    loss += e;
                    gx[i] += fx;
                    gy[i] += fy;
                    gx[j] -= fx;
                    gy[j] -= fy;
                }
            }
        }

        // 4. Rail corridor & station exclusion zones (always stiff so entities flow around tracks).
        let rail_stiff = 25.0 + lambda_ov;
        for &(rcx, rcy, rhx, rhy) in &self.exclusions {
            for i in 0..n {
                let dx_req = self.hx[i] + rhx;
                let dy_req = self.hy[i] + rhy;
                if (x[i] - rcx).abs() >= dx_req || (y[i] - rcy).abs() >= dy_req {
                    continue;
                }
                let (e, fx, fy) =
                    smooth_box_repulsion(x[i], y[i], rcx, rcy, dx_req, dy_req, rail_stiff);
                loss += e;
                gx[i] += fx;
                gy[i] += fy;
            }
        }

        // 5. Stamp boundary walls (keep 2-tile outer margin for power/pipes and right/bottom border)
        //    plus gentle compaction pull toward stamp center.
        let wall_k = 30.0;
        let cx = 0.5 * self.width;
        let cy = 0.5 * self.height;
        for i in 0..n {
            let xmin = 2.0 + self.hx[i];
            let xmax = (self.width - 3.0 - self.hx[i]).max(xmin);
            let ymin = 2.0 + self.hy[i];
            let ymax = (self.height - 3.0 - self.hy[i]).max(ymin);
            if x[i] < xmin {
                let v = xmin - x[i];
                loss += 0.5 * wall_k * v * v;
                gx[i] -= wall_k * v;
            } else if x[i] > xmax {
                let v = x[i] - xmax;
                loss += 0.5 * wall_k * v * v;
                gx[i] += wall_k * v;
            }
            if y[i] < ymin {
                let v = ymin - y[i];
                loss += 0.5 * wall_k * v * v;
                gy[i] -= wall_k * v;
            } else if y[i] > ymax {
                let v = y[i] - ymax;
                loss += 0.5 * wall_k * v * v;
                gy[i] += wall_k * v;
            }
            // Gentle compaction pull toward center.
            let dx = x[i] - cx;
            let dy = y[i] - cy;
            loss += 0.5 * self.gamma_compact * (dx * dx + dy * dy);
            gx[i] += self.gamma_compact * dx;
            gy[i] += self.gamma_compact * dy;
        }

        loss
    }
}

/// Build the continuous placement problem from a `FactoryGenome` and catalog flow graph.
pub fn build_problem(g: &FactoryGenome, ctx: &Ctx<'_>) -> ContinuousProblem {
    let n_m = g.machines.len();
    let n_b = g.beacons.len();
    let n = n_m + n_b;
    let mut hx = Vec::with_capacity(n);
    let mut hy = Vec::with_capacity(n);
    let mut beacon_val = Vec::with_capacity(n_m);
    let mut beacon_reach = Vec::with_capacity(n_m);

    let power_focus = g.focus[1] >= 0.45;
    for m in &g.machines {
        let rname = m.recipe.as_deref();
        let s = footprint(ctx, rname) as f64;
        let wet = is_wet(ctx, rname);
        let extra = g.spacing as f64 * 0.35;
        if wet {
            hx.push(0.5 * s + 1.35 + extra);
            hy.push(0.5 * s + 1.35 + extra);
        } else {
            // Dry machines can pack flush along x, reserving average 1.5-tile alley along y.
            hx.push(0.5 * s + 0.10 + extra);
            hy.push(0.5 * s + 0.85 + extra);
        }
        let pname = super::realize::machine_proto(ctx, rname);
        let base_kw = ctx.catalog.entity(pname).and_then(|e| e.energy_usage_kw).unwrap_or(200.0);
        let prod_eligible = rname.map_or(true, |r| ctx.catalog.recipes[r].allow_productivity);
        let val = if power_focus {
            // Efficiency beacons save huge power on 4x-prod2 assemblers (1275 kW) and oil refineries.
            if prod_eligible && base_kw >= 180.0 {
                base_kw / 300.0
            } else {
                0.2
            }
        } else {
            // Speed beacons multiply craft rate most on high-utilization intermediates & packs.
            if rname.is_none() {
                0.8
            } else if prod_eligible {
                1.2
            } else {
                0.6
            }
        };
        beacon_val.push(val);
        // 3x3 beacon supply box (9x9) covers a s x s machine when center distance <= 4.5 + s/2 - 0.5.
        beacon_reach.push(4.0 + 0.5 * s);
    }
    for _ in 0..n_b {
        hx.push(1.55);
        hy.push(1.55);
    }

    // Build item -> producer machine indices and item -> station anchor positions.
    let mut item_producers: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, m) in g.machines.iter().enumerate() {
        if let Some(r) = &m.recipe {
            for res in &ctx.catalog.recipes[r].results {
                item_producers.entry(res.name.clone()).or_default().push(i);
            }
        }
    }
    let mut item_stations: HashMap<String, Vec<(f64, f64)>> = HashMap::new();
    let mut exclusions: Vec<(f64, f64, f64, f64)> = Vec::new();
    for &ty in &g.tracks {
        exclusions.push((0.5 * g.width as f64, ty as f64 + 1.0, 0.5 * g.width as f64, 2.2));
    }
    for s in &g.stations {
        let y_main = g.tracks[s.track_idx];
        let (rx0, ry0, rw, rh, x_base, y_rail) = match s.kind {
            StationKind::PullOffSiding => (s.x - 1, y_main, 68, 10, s.x + 20, y_main + 6),
            StationKind::DirectThrough => (s.x, y_main - 2, 26, 6, s.x, y_main),
        };
        exclusions.push((
            rx0 as f64 + 0.5 * rw as f64,
            ry0 as f64 + 0.5 * rh as f64,
            0.5 * rw as f64 + 0.5,
            0.5 * rh as f64 + 0.5,
        ));
        for (dx, cargo) in [(12.5, &s.w1_cargo), (5.5, &s.w2_cargo)] {
            let ax = x_base as f64 + dx;
            let ay = y_rail as f64 - 1.5;
            for c in cargo {
                item_stations.entry(c.item.clone()).or_default().push((ax, ay));
            }
        }
    }

    // Construct catalog-derived flow attraction edges between machines and to station anchors.
    let mut edges: Vec<(usize, usize, f64)> = Vec::new();
    let mut anchors: Vec<(usize, f64, f64, f64)> = Vec::new();
    for (ci, m) in g.machines.iter().enumerate() {
        let ings: Vec<(String, f64)> = match &m.recipe {
            Some(r) => {
                let rd = &ctx.catalog.recipes[r];
                let t = rd.energy_required.unwrap_or(0.5).max(0.5);
                rd.ingredients.iter().map(|i| (i.name.clone(), i.amount / t)).collect()
            }
            None => PRODUCED_SCIENCE_PACKS.iter().map(|s| ((*s).to_owned(), 0.25)).collect(),
        };
        for (item, rate) in ings {
            let w_base = (rate.sqrt() * 0.8).clamp(0.15, 2.5);
            if EXTERNAL_SOLID_INPUTS.contains(&item.as_str()) {
                if let Some(sts) = item_stations.get(&item) {
                    // Attract toward the nearest station supplying this raw item.
                    let (ax, ay) = sts
                        .iter()
                        .copied()
                        .min_by(|a, b| {
                            let da = (a.0 - m.x as f64).hypot(a.1 - m.y as f64);
                            let db = (b.0 - m.x as f64).hypot(b.1 - m.y as f64);
                            da.total_cmp(&db)
                        })
                        .unwrap();
                    anchors.push((ci, ax, ay, w_base * 1.4));
                }
            } else if let Some(prods) = item_producers.get(&item) {
                // Connect to up to 3 producer instances (stride-matched so many-to-many forms
                // localized sub-clusters rather than collapsing into one giant ball).
                let k = prods.len().min(3);
                let step_w = w_base / k as f64;
                for t in 0..k {
                    let pi = prods[(ci + t) % prods.len()];
                    if pi != ci {
                        edges.push((pi, ci, step_w));
                    }
                }
            }
        }
    }

    ContinuousProblem {
        width: g.width as f64,
        height: g.height as f64,
        n_machines: n_m,
        n_beacons: n_b,
        hx,
        hy,
        beacon_val,
        beacon_reach,
        edges,
        anchors,
        exclusions,
        beta_beacon: if power_focus { 20.0 } else { 15.0 },
        alpha_wire: 3.2,
        gamma_compact: 0.02,
    }
}

/// Run differentiable homotopy placement (Adam + exponential overlap continuation) directly
/// on `g`, writing snapped integer coordinates, facing-alley dock sides, and 1-tile DI
/// pairs back into `g`.
pub fn optimize_genome(g: &mut FactoryGenome, ctx: &Ctx<'_>, steps: usize, rng: &mut ChaCha8Rng) {
    g.normalize();
    let mut prob = build_problem(g, ctx);
    let n = prob.n_nodes();
    if n == 0 {
        return;
    }
    let beta_full = prob.beta_beacon;

    // Initialize continuous centers from current genome coordinates plus tiny jitter to
    // break exact symmetries cleanly.
    let mut x = Vec::with_capacity(n);
    let mut y = Vec::with_capacity(n);
    for m in &g.machines {
        let s = footprint(ctx, m.recipe.as_deref()) as f64;
        x.push(m.x as f64 + 0.5 * s + rng.gen_range(-0.6..0.6));
        y.push(m.y as f64 + 0.5 * s + rng.gen_range(-0.6..0.6));
    }
    for b in &g.beacons {
        x.push(b.x as f64 + 1.5 + rng.gen_range(-0.6..0.6));
        y.push(b.y as f64 + 1.5 + rng.gen_range(-0.6..0.6));
    }

    let mut gx = vec![0.0; n];
    let mut gy = vec![0.0; n];
    let mut mx = vec![0.0; n];
    let mut my = vec![0.0; n];
    let mut vx = vec![0.0; n];
    let mut vy = vec![0.0; n];
    let (b1, b2, eps) = (0.85f64, 0.99f64, 1e-8f64);
    let steps = steps.max(10);

    for step in 0..steps {
        let u = step as f64 / (steps - 1) as f64;
        // Two-stage homotopy:
        // - Early (u < 0.35): wirelength dominates so flow-coupled chains & station consumers
        //   cross the canvas freely before beacons or overlap lock them in.
        // - Mid -> late: ramp beacon coupling and overlap stiffness exponentially.
        prob.beta_beacon = beta_full * (0.15 + 0.85 * (u * 1.4).min(1.0));
        let lambda_ov = 0.015 * (2800.0f64).powf(u);
        prob.eval_and_grad(&x, &y, lambda_ov, &mut gx, &mut gy);

        let lr = 2.6 * (0.08 + 0.92 * 0.5 * (1.0 + (std::f64::consts::PI * u).cos()));
        let t = (step + 1) as i32;
        let bc1 = 1.0 - b1.powi(t);
        let bc2 = 1.0 - b2.powi(t);

        for i in 0..n {
            // Clip extreme gradients during early overlap spikes.
            let gxi = gx[i].clamp(-60.0, 60.0);
            let gyi = gy[i].clamp(-60.0, 60.0);
            mx[i] = b1 * mx[i] + (1.0 - b1) * gxi;
            my[i] = b1 * my[i] + (1.0 - b1) * gyi;
            vx[i] = b2 * vx[i] + (1.0 - b2) * gxi * gxi;
            vy[i] = b2 * vy[i] + (1.0 - b2) * gyi * gyi;
            let dx = lr * (mx[i] / bc1) / ((vx[i] / bc2).sqrt() + eps);
            let dy = lr * (my[i] / bc1) / ((vy[i] / bc2).sqrt() + eps);
            x[i] = (x[i] - dx).clamp(1.5, prob.width - 2.5);
            y[i] = (y[i] - dy).clamp(1.5, prob.height - 2.5);
        }
    }

    // Write snapped top-left integer coordinates back into the genome.
    let n_m = g.machines.len();
    for (i, m) in g.machines.iter_mut().enumerate() {
        let s = footprint(ctx, m.recipe.as_deref()) as f64;
        m.x = (x[i] - 0.5 * s).round().clamp(2.0, prob.width - s - 3.0) as i32;
        m.y = (y[i] - 0.5 * s).round().clamp(2.0, prob.height - s - 3.0) as i32;
    }

    // Orient dry machine docks away from nearest beacons and toward facing neighbors to
    // form clean 3-tile shared requester alleys.
    for i in 0..n_m {
        if is_wet(ctx, g.machines[i].recipe.as_deref()) {
            continue;
        }
        let mut by_sum = 0.0;
        let mut bn = 0;
        for bi in 0..prob.n_beacons {
            let b = n_m + bi;
            if (x[b] - x[i]).abs() <= 6.0 && (y[b] - y[i]).abs() <= 6.0 {
                by_sum += y[b] - y[i];
                bn += 1;
            }
        }
        if bn > 0 {
            g.machines[i].dock = if by_sum >= 0.0 { 0 } else { 8 };
        } else {
            g.machines[i].dock = if (g.machines[i].y / 5) % 2 == 0 { 8 } else { 0 };
        }
    }

    // Emergent 1-tile DI snap: if DREAMPlace pulled a high-flow dry producer/consumer pair
    // within 5.5 tiles, snap the producer to an exact 1-tile gap with docks facing away.
    if g.allow_di {
        let mut snapped = vec![false; n_m];
        for &(pi, ci, w) in &prob.edges {
            if w < 0.35 || snapped[pi] || snapped[ci] {
                continue;
            }
            if is_wet(ctx, g.machines[pi].recipe.as_deref())
                || is_wet(ctx, g.machines[ci].recipe.as_deref())
                || g.machines[ci].recipe.is_none()
            {
                continue;
            }
            let d = (x[pi] - x[ci]).hypot(y[pi] - y[ci]);
            if d > 5.5 {
                continue;
            }
            let sp = footprint(ctx, g.machines[pi].recipe.as_deref());
            let sc = footprint(ctx, g.machines[ci].recipe.as_deref());
            if sp != 3 || sc != 3 {
                continue;
            }
            let (cx, cy) = (g.machines[ci].x, g.machines[ci].y);
            if (x[pi] - x[ci]).abs() >= (y[pi] - y[ci]).abs() {
                let side = if x[pi] >= x[ci] { sc + 1 } else { -sp - 1 };
                g.machines[pi].x = (cx + side).clamp(2, g.width - sp - 3);
                g.machines[pi].y = cy;
                g.machines[pi].dock = g.machines[ci].dock;
            } else {
                let (dy, pdock, cdock) = if y[pi] >= y[ci] { (sc + 1, 8, 0) } else { (-sp - 1, 0, 8) };
                g.machines[pi].x = cx;
                g.machines[pi].y = (cy + dy).clamp(2, g.height - sp - 3);
                g.machines[pi].dock = pdock;
                g.machines[ci].dock = cdock;
            }
            snapped[pi] = true;
            snapped[ci] = true;
        }
    }

    // Write snapped beacons back, pruning orphan beacons that cover < 2 machines.
    let mut kept_beacons = Vec::with_capacity(g.beacons.len());
    for (bi, mut b) in g.beacons.drain(..).enumerate() {
        let idx = n_m + bi;
        let bx = (x[idx] - 1.5).round().clamp(2.0, prob.width - 6.0) as i32;
        let by = (y[idx] - 1.5).round().clamp(2.0, prob.height - 6.0) as i32;
        let touches = g.machines.iter().filter(|m| {
            let s = footprint(ctx, m.recipe.as_deref());
            bx - 3 < m.x + s && bx + 6 > m.x && by - 3 < m.y + s && by + 6 > m.y
        }).count();
        if touches >= 2 {
            b.x = bx;
            b.y = by;
            kept_beacons.push(b);
        }
    }
    // For power-focused regimes, top up efficiency beacons at high-sharing centers.
    if g.focus[1] >= 0.55 && kept_beacons.len() < g.machines.len() / 2 {
        let mut cands: Vec<(usize, i32, i32)> = Vec::new();
        for by in (4..g.height - 6).step_by(3) {
            for bx in (4..g.width - 6).step_by(3) {
                let hits = g.machines.iter().filter(|m| {
                    let s = footprint(ctx, m.recipe.as_deref());
                    let prod = m.recipe.as_deref().map_or(false, |r| ctx.catalog.recipes[r].allow_productivity);
                    prod && bx - 3 < m.x + s && bx + 6 > m.x && by - 3 < m.y + s && by + 6 > m.y
                }).count();
                if hits >= 4 {
                    cands.push((hits, bx, by));
                }
            }
        }
        cands.sort_by_key(|c| std::cmp::Reverse(c.0));
        for (_, bx, by) in cands.into_iter().take(24) {
            if kept_beacons.iter().all(|b| (b.x - bx).abs() >= 3 || (b.y - by).abs() >= 3) {
                kept_beacons.push(super::genome::BeaconGene { x: bx, y: by, modules: ModuleChoice::Efficiency });
            }
        }
    }
    g.beacons = kept_beacons;
    g.normalize();
}
