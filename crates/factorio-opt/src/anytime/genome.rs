//! Mutable, serializable factory genome. Everything here is a search variable:
//! stamp size, rail tracks and stations, machine inventory and coordinates,
//! beacons, module mixes and transport preferences.
use serde::{Deserialize, Serialize};

/// Module mix for a slot group. Productivity is never a choice: the contract
/// forces Prod 2 wherever it is allowed, so realization applies it automatically.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModuleChoice {
    Speed,
    Efficiency,
    SpeedEff,
    Empty,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StationKind {
    /// Curved 4-piece pull-off siding 6 tiles south of the mainline.
    PullOffSiding,
    /// Station sits directly on the mainline.
    DirectThrough,
}

/// One wagon cargo entry: external item and its slot weight (16..=100).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CargoGene {
    pub item: String,
    pub weight: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StationGene {
    pub track_idx: usize,
    /// For sidings: split x. For direct stations: west end of the parked consist.
    pub x: i32,
    pub kind: StationKind,
    /// Wagon nearest the stop.
    pub w1_cargo: Vec<CargoGene>,
    pub w2_cargo: Vec<CargoGene>,
    /// Unload arm counts for (w1, w2), 1..=10 each (north + south on sidings).
    pub arms: (u8, u8),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MachineGene {
    pub x: i32,
    pub y: i32,
    pub dir: u8,
    /// `None` = lab.
    pub recipe: Option<String>,
    pub modules: ModuleChoice,
    /// Side that carries the 2-tile inserter + chest service strip (0 N, 4 E, 8 S, 12 W).
    /// The other three sides may sit flush against machines or beacons.
    #[serde(default)]
    pub dock: u8,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BeaconGene {
    pub x: i32,
    pub y: i32,
    pub modules: ModuleChoice,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FactoryGenome {
    pub width: i32,
    pub height: i32,
    /// Mainline y coordinates (even).
    pub tracks: Vec<i32>,
    pub stations: Vec<StationGene>,
    pub machines: Vec<MachineGene>,
    pub beacons: Vec<BeaconGene>,
    /// Extra free tiles between machine footprints beyond dock strips (0 = flush).
    pub spacing: i32,
    /// Dock ring kept free of beacons around each machine (1 or 2).
    pub beacon_clear: i32,
    pub allow_di: bool,
    pub allow_belts: bool,
    /// Scalarization weights used by the Metal module polish (density, power, UPS).
    pub focus: [f64; 3],
}

impl FactoryGenome {
    pub fn machine_count(&self, recipe: Option<&str>) -> usize {
        self.machines.iter().filter(|m| m.recipe.as_deref() == recipe).count()
    }

    /// Keep geometry legal-ish after arbitrary edits: even dims, tracks inside the
    /// stamp, stations referencing existing tracks, every wagon non-empty.
    pub fn normalize(&mut self) {
        self.width = (self.width.clamp(74, 158) / 2) * 2;
        self.height = (self.height.clamp(60, 158) / 2) * 2;
        self.spacing = self.spacing.clamp(0, 6);
        for m in &mut self.machines {
            m.dock = (m.dock / 4 % 4) * 4;
        }
        self.beacon_clear = self.beacon_clear.clamp(1, 2);
        let hmax = self.height - 14;
        for t in &mut self.tracks {
            *t = ((*t).clamp(8, hmax.max(8)) / 2) * 2;
        }
        self.tracks.sort_unstable();
        self.tracks.dedup();
        if self.tracks.is_empty() {
            self.tracks.push(((self.height / 3) / 2) * 2);
        }
        let nt = self.tracks.len();
        for s in &mut self.stations {
            s.track_idx = s.track_idx.min(nt - 1);
            s.x = (s.x.max(0) / 2) * 2;
            let max_arms = if s.kind == StationKind::PullOffSiding { 10 } else { 5 };
            s.arms = (s.arms.0.clamp(1, max_arms), s.arms.1.clamp(1, max_arms));
            for c in s.w1_cargo.iter_mut().chain(s.w2_cargo.iter_mut()) {
                c.weight = c.weight.clamp(16, 100);
            }
            if s.w1_cargo.is_empty() && s.w2_cargo.len() > 1 {
                let c = s.w2_cargo.pop().unwrap();
                s.w1_cargo.push(c);
            }
            if s.w2_cargo.is_empty() && s.w1_cargo.len() > 1 {
                let c = s.w1_cargo.pop().unwrap();
                s.w2_cargo.push(c);
            }
        }
        // Drop tracks nobody uses (keeps realization free of orphan rails).
        let used: Vec<usize> = (0..nt).filter(|&i| self.stations.iter().any(|s| s.track_idx == i)).collect();
        if !used.is_empty() && used.len() < nt {
            let remap: Vec<Option<usize>> = (0..nt).map(|i| used.iter().position(|&u| u == i)).collect();
            self.tracks = used.iter().map(|&i| self.tracks[i]).collect();
            for s in &mut self.stations {
                s.track_idx = remap[s.track_idx].unwrap_or(0);
            }
        }
        let sum: f64 = self.focus.iter().map(|f| f.max(0.01)).sum();
        for f in &mut self.focus {
            *f = f.max(0.01) / sum;
        }
    }
}
