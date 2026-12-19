//! MOME archive: behavioral grid of bounded per-cell 3D Pareto fronts, plus a
//! global front and RefHV. Atomic JSON checkpoints.
use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::genome::FactoryGenome;
use crate::synth::{dominates_3d, normalized_hypervolume_3d, pareto_indices_3d, FactoryGrade};

/// Same reference scale as `grade_synth` so RefHV is apples-to-apples.
pub const REF_SCALE: [f64; 3] = [30.0, 1000.0, 3000.0];
const CELL_CAP: usize = 10;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Elite {
    pub genome: FactoryGenome,
    pub obj: [f64; 3],
    pub spm: f64,
    pub power_mw: f64,
    pub machines: usize,
    pub beacons: usize,
    pub di_belt_share: f64,
}

impl Elite {
    pub fn from_grade(genome: FactoryGenome, g: &FactoryGrade) -> Self {
        let tot = (g.di_ips + g.belt_ips + g.bot_ips).max(1e-9);
        Self {
            genome,
            obj: [g.spm_per_1000_tiles, g.spm_per_gw, g.spm_per_inc_ms],
            spm: g.effective_spm,
            power_mw: g.total_power_mw,
            machines: g.machine_count,
            beacons: g.beacon_count,
            di_belt_share: (g.di_ips + g.belt_ips) / tot,
        }
    }
    /// (beacon_per_machine bin, DI+belt share bin, SPM scale bin).
    pub fn descriptor(&self) -> (u8, u8, u8) {
        let bpm = self.beacons as f64 / self.machines.max(1) as f64;
        let b = [0.0001, 0.25, 0.55, 0.9].iter().filter(|&&t| bpm >= t).count() as u8;
        let d = [0.03, 0.12, 0.3].iter().filter(|&&t| self.di_belt_share >= t).count() as u8;
        let s = [45.0, 70.0, 110.0].iter().filter(|&&t| self.spm >= t).count() as u8;
        (b, d, s)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Archive {
    pub cells: BTreeMap<String, Vec<Elite>>,
    /// Protected unbounded global 3D Pareto front so RefHV is strictly non-decreasing
    /// and extreme corner specialists are never evicted by per-cell caps.
    #[serde(default)]
    pub global_front: Vec<Elite>,
    pub evals: u64,
    pub valid: u64,
    pub gpu_evals: u64,
    pub elapsed_secs: f64,
}

fn key(d: (u8, u8, u8)) -> String {
    format!("{}-{}-{}", d.0, d.1, d.2)
}

impl Archive {
    /// Insert if non-dominated within its cell or the global front.
    /// Returns (cell_improved, global_improved).
    pub fn insert(&mut self, e: Elite) -> (bool, bool) {
        if !e.obj.iter().all(|v| v.is_finite() && *v > 0.0) {
            return (false, false);
        }
        let global_new = !self.global_front.iter().any(|o| dominates_3d(o.obj, e.obj) || o.obj == e.obj);
        if global_new {
            self.global_front.retain(|o| !dominates_3d(e.obj, o.obj));
            self.global_front.push(e.clone());
        }
        let cell = self.cells.entry(key(e.descriptor())).or_default();
        if cell.iter().any(|o| dominates_3d(o.obj, e.obj) || o.obj == e.obj) {
            return (false, global_new);
        }
        cell.retain(|o| !dominates_3d(e.obj, o.obj));
        cell.push(e);
        if cell.len() > CELL_CAP {
            // Protect per-cell extreme corners along all 3 objectives before pruning.
            let mut protected = [0usize; 3];
            for k in 0..3 {
                protected[k] = (0..cell.len())
                    .max_by(|&a, &b| cell[a].obj[k].total_cmp(&cell[b].obj[k]))
                    .unwrap();
            }
            if let Some(i) = (0..cell.len())
                .filter(|idx| !protected.contains(idx))
                .min_by(|&a, &b| score(&cell[a]).total_cmp(&score(&cell[b])))
            {
                cell.remove(i);
            }
        }
        (true, global_new)
    }

    pub fn all(&self) -> impl Iterator<Item = &Elite> {
        self.cells.values().flatten()
    }

    pub fn global(&self) -> Vec<&Elite> {
        if !self.global_front.is_empty() {
            return self.global_front.iter().collect();
        }
        let all: Vec<&Elite> = self.all().collect();
        let pts: Vec<[f64; 3]> = all.iter().map(|e| e.obj).collect();
        pareto_indices_3d(&pts).into_iter().map(|i| all[i]).collect()
    }

    pub fn ref_hv(&self) -> f64 {
        let pts: Vec<[f64; 3]> = self.global().iter().map(|e| e.obj).collect();
        normalized_hypervolume_3d(&pts, REF_SCALE)
    }

    pub fn best(&self) -> [f64; 3] {
        let mut b = [0.0f64; 3];
        for e in self.global().into_iter().chain(self.all()) {
            for k in 0..3 {
                b[k] = b[k].max(e.obj[k]);
            }
        }
        b
    }

    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join("archive.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(self)?)?;
        std::fs::rename(tmp, dir.join("archive.json"))
    }

    pub fn load(dir: &Path) -> std::io::Result<Self> {
        let bytes = std::fs::read(dir.join("archive.json"))?;
        serde_json::from_slice(&bytes).map_err(std::io::Error::other)
    }
}

fn score(e: &Elite) -> f64 {
    (0..3).map(|k| e.obj[k] / REF_SCALE[k]).sum()
}
