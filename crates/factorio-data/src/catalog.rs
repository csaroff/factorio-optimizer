//! Typed loader and contract validator for Factorio 2.1 data/catalog.json.
//!
//! The catalog is intentionally permissive on input: the extractor may encode
//! collections as either maps (keyed by name) or arrays (with a `name` field),
//! and a few scalar fields have convenient shorthand forms.  In memory the
//! shape is normalized into strongly typed structs with typed accessors.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::Path;

use serde::de::{self, DeserializeOwned, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

// ---------------------------------------------------------------------------
// Geometry & direction helpers
// ---------------------------------------------------------------------------

/// A 2D point/vector in Factorio tile coordinates.
#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq)]
pub struct Vec2 {
    pub x: f64,
    pub y: f64,
}

impl Vec2 {
    pub const ZERO: Self = Self { x: 0.0, y: 0.0 };

    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }

    pub fn add(self, other: Self) -> Self {
        Self::new(self.x + other.x, self.y + other.y)
    }

    pub fn sub(self, other: Self) -> Self {
        Self::new(self.x - other.x, self.y - other.y)
    }

    pub fn scale(self, factor: f64) -> Self {
        Self::new(self.x * factor, self.y * factor)
    }

    /// Rotate by `quarter_turns` * 90 degrees clockwise in screen coordinates
    /// (x right, y down).  This matches Factorio's direction numbering:
    /// north -> east -> south -> west as the direction value increases by 4.
    pub fn rotated_quarter_turns(self, quarter_turns: i32) -> Self {
        match quarter_turns.rem_euclid(4) {
            0 => self,
            1 => Self::new(-self.y, self.x),
            2 => Self::new(-self.x, -self.y),
            _ => Self::new(self.y, -self.x),
        }
    }

    pub fn rotated_around(self, pivot: Self, quarter_turns: i32) -> Self {
        self.sub(pivot)
            .rotated_quarter_turns(quarter_turns)
            .add(pivot)
    }

    pub fn distance(self, other: Self) -> f64 {
        let dx = self.x - other.x;
        let dy = self.y - other.y;
        (dx * dx + dy * dy).sqrt()
    }

    pub fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite()
    }
}

impl From<(f64, f64)> for Vec2 {
    fn from((x, y): (f64, f64)) -> Self {
        Self::new(x, y)
    }
}

impl<'de> Deserialize<'de> for Vec2 {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Object { x: f64, y: f64 },
            Array([f64; 2]),
            NamedArray { x: f64, y: f64 },
        }

        match Repr::deserialize(deserializer)? {
            Repr::Object { x, y } => Ok(Self::new(x, y)),
            Repr::Array([x, y]) => Ok(Self::new(x, y)),
            Repr::NamedArray { x, y } => Ok(Self::new(x, y)),
        }
    }
}

/// Axis-aligned bounding box.  Accepts `{min,max}`, `[[x,y],[x,y]]`, or
/// `[min_x, min_y, max_x, max_y]` when deserializing.
#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
pub struct Box2 {
    pub min: Vec2,
    pub max: Vec2,
}

impl Box2 {
    pub const fn new(min: Vec2, max: Vec2) -> Self {
        Self { min, max }
    }

    pub fn from_xywh(min_x: f64, min_y: f64, width: f64, height: f64) -> Self {
        Self::new(
            Vec2::new(min_x, min_y),
            Vec2::new(min_x + width, min_y + height),
        )
    }

    pub fn from_center_size(center: Vec2, width: f64, height: f64) -> Self {
        let half_w = width / 2.0;
        let half_h = height / 2.0;
        Self::new(
            Vec2::new(center.x - half_w, center.y - half_h),
            Vec2::new(center.x + half_w, center.y + half_h),
        )
    }

    pub fn width(&self) -> f64 {
        self.max.x - self.min.x
    }

    pub fn height(&self) -> f64 {
        self.max.y - self.min.y
    }

    pub fn center(&self) -> Vec2 {
        Vec2::new(
            (self.min.x + self.max.x) / 2.0,
            (self.min.y + self.max.y) / 2.0,
        )
    }

    pub fn contains(&self, point: Vec2) -> bool {
        point.x >= self.min.x
            && point.x <= self.max.x
            && point.y >= self.min.y
            && point.y <= self.max.y
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        self.min.x < other.max.x
            && self.max.x > other.min.x
            && self.min.y < other.max.y
            && self.max.y > other.min.y
    }

    /// Rotate the box around the origin by quarter turns and normalize min/max.
    pub fn rotated_quarter_turns(&self, quarter_turns: i32) -> Self {
        let a = self.min.rotated_quarter_turns(quarter_turns);
        let b = self.max.rotated_quarter_turns(quarter_turns);
        Self::new(
            Vec2::new(a.x.min(b.x), a.y.min(b.y)),
            Vec2::new(a.x.max(b.x), a.y.max(b.y)),
        )
    }

    pub fn rotated_around(&self, pivot: Vec2, quarter_turns: i32) -> Self {
        let a = self.min.rotated_around(pivot, quarter_turns);
        let b = self.max.rotated_around(pivot, quarter_turns);
        Self::new(
            Vec2::new(a.x.min(b.x), a.y.min(b.y)),
            Vec2::new(a.x.max(b.x), a.y.max(b.y)),
        )
    }
}

impl<'de> Deserialize<'de> for Box2 {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Object { min: Vec2, max: Vec2 },
            Corners([Vec2; 2]),
            Flat([f64; 4]),
        }

        match Repr::deserialize(deserializer)? {
            Repr::Object { min, max } => Ok(Self::new(min, max)),
            Repr::Corners([a, b]) => Ok(Self::new(
                Vec2::new(a.x.min(b.x), a.y.min(b.y)),
                Vec2::new(a.x.max(b.x), a.y.max(b.y)),
            )),
            Repr::Flat([x1, y1, x2, y2]) => Ok(Self::new(
                Vec2::new(x1.min(x2), y1.min(y2)),
                Vec2::new(x1.max(x2), y1.max(y2)),
            )),
        }
    }
}

/// Factorio 2.0/2.1 direction value: 0..=15, with 4 values per 90 degrees.
pub type Direction = u8;

pub const DIRECTION_COUNT: u8 = 16;
pub const DIRECTION_NORTH: Direction = 0;
pub const DIRECTION_EAST: Direction = 4;
pub const DIRECTION_SOUTH: Direction = 8;
pub const DIRECTION_WEST: Direction = 12;

/// Normalize an arbitrary signed direction/step value into 0..=15.
pub fn normalize_direction(direction: i32) -> Direction {
    direction.rem_euclid(DIRECTION_COUNT as i32) as Direction
}

/// Rotate a 16-way direction by `quarter_turns` * 90 degrees.
pub fn rotate_direction(direction: Direction, quarter_turns: i32) -> Direction {
    normalize_direction(direction as i32 + quarter_turns * 4)
}

/// Rotate a 16-way direction by `steps` * 22.5 degrees.
pub fn rotate_direction_steps(direction: Direction, steps: i32) -> Direction {
    normalize_direction(direction as i32 + steps)
}

pub fn opposite_direction(direction: Direction) -> Direction {
    rotate_direction(direction, 2)
}

pub fn is_valid_direction(direction: Direction) -> bool {
    direction < DIRECTION_COUNT
}

pub fn is_cardinal_direction(direction: Direction) -> bool {
    direction < DIRECTION_COUNT && direction % 4 == 0
}

/// Angle in radians measured clockwise from north.
pub fn direction_angle_radians(direction: Direction) -> f64 {
    normalize_direction(direction as i32) as f64 * std::f64::consts::PI / 8.0
}

/// Unit vector for a 16-way direction.  North is (0, -1), east is (1, 0).
pub fn direction_vector(direction: Direction) -> Vec2 {
    let theta = direction_angle_radians(direction);
    Vec2::new(theta.sin(), -theta.cos())
}

/// Rotate a point around `pivot` by quarter turns.
pub fn rotate_point(point: Vec2, pivot: Vec2, quarter_turns: i32) -> Vec2 {
    point.rotated_around(pivot, quarter_turns)
}

// ---------------------------------------------------------------------------
// Catalog types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Metadata {
    #[serde(default)]
    pub factorio_version: String,
    #[serde(default)]
    pub base_only: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PipeConnection {
    #[serde(default)]
    pub position: Vec2,
    #[serde(default, deserialize_with = "de_direction")]
    pub direction: Direction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow_direction: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FluidBox {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub production_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<f64>,
    #[serde(
        default,
        deserialize_with = "de_pipe_connections",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub pipe_connections: Vec<PipeConnection>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Entity descriptor extracted from Factorio prototypes/catalog.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EntitySpec {
    #[serde(default)]
    pub name: String,
    #[serde(rename = "type", alias = "entity_type", default)]
    pub entity_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collision_box: Option<Box2>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tile_width: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tile_height: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crafting_speed: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub energy_usage_kw: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain_kw: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub energy_source_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_slots: Option<u32>,
    #[serde(default, deserialize_with = "de_string_vec")]
    pub allowed_effects: Vec<String>,
    #[serde(default, deserialize_with = "de_fluid_boxes")]
    pub fluid_boxes: Vec<FluidBox>,

    // Beacon fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supply_area_distance: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distribution_effectivity: Option<f64>,
    #[serde(default, deserialize_with = "de_f64_vec")]
    pub profile: Vec<f64>,

    // Substation / roboport fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum_wire_distance: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logistics_radius: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub construction_radius: Option<f64>,
    #[serde(default, deserialize_with = "de_vec2_vec")]
    pub charging_offsets: Vec<Vec2>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charging_energy_kw: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub robot_slots_count: Option<u32>,

    // Transport / belt / inserter / vehicle / chest fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<f64>,
    #[serde(
        alias = "items_per_second",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub items_per_sec: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_distance: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inserter_speed: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension_speed: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation_speed: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_stack_size: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack_size_bonus: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory_size: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_power_kw: Option<f64>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl EntitySpec {
    pub fn is_beacon(&self) -> bool {
        self.entity_type == "beacon"
    }

    pub fn footprint(&self) -> (f64, f64) {
        (
            self.tile_width.unwrap_or(1.0),
            self.tile_height.unwrap_or(1.0),
        )
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq)]
pub struct ModuleEffects {
    #[serde(default, alias = "speed_bonus")]
    pub speed: f64,
    #[serde(default, alias = "productivity_bonus")]
    pub productivity: f64,
    #[serde(default, alias = "consumption_bonus")]
    pub consumption: f64,
    #[serde(default)]
    pub pollution: f64,
    #[serde(default)]
    pub quality: f64,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct ModuleSpec {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<u32>,
    pub effects: ModuleEffects,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl<'de> Deserialize<'de> for ModuleSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let mut object = match value {
            Value::Object(map) => map,
            _ => return Err(de::Error::custom("module spec must be an object")),
        };

        let name = take_string(&mut object, "name").unwrap_or_default();
        let category =
            take_string(&mut object, "category").or_else(|| take_string(&mut object, "type"));
        let tier = take_u32(&mut object, "tier");

        let effects = if let Some(effect_value) =
            object.remove("effects").or_else(|| object.remove("effect"))
        {
            serde_json::from_value::<ModuleEffects>(effect_value).map_err(de::Error::custom)?
        } else {
            ModuleEffects::default()
        };

        let mut spec = ModuleSpec {
            name,
            category,
            tier,
            effects,
            extra: object,
        };

        // Accept flat effect fields as well, preferring explicit values when
        // present at the top level.
        if let Some(v) = take_f64(&mut spec.extra, "speed") {
            spec.effects.speed = v;
        }
        if let Some(v) = take_f64(&mut spec.extra, "productivity") {
            spec.effects.productivity = v;
        }
        if let Some(v) = take_f64(&mut spec.extra, "consumption") {
            spec.effects.consumption = v;
        }
        if let Some(v) = take_f64(&mut spec.extra, "pollution") {
            spec.effects.pollution = v;
        }
        if let Some(v) = take_f64(&mut spec.extra, "quality") {
            spec.effects.quality = v;
        }

        Ok(spec)
    }
}

impl ModuleSpec {
    pub fn effects(&self) -> ModuleEffects {
        self.effects
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct RecipeIngredient {
    #[serde(rename = "type", alias = "kind", default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub amount: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct RecipeProduct {
    #[serde(rename = "type", alias = "kind", default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probability: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalyst_amount: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignored_by_productivity: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RecipeSpec {
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, alias = "energy", skip_serializing_if = "Option::is_none")]
    pub energy_required: Option<f64>,
    #[serde(default)]
    pub ingredients: Vec<RecipeIngredient>,
    #[serde(default, alias = "products")]
    pub results: Vec<RecipeProduct>,
    #[serde(default)]
    pub allow_productivity: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_product: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl RecipeSpec {
    pub fn ingredient_names(&self) -> impl Iterator<Item = &str> {
        self.ingredients.iter().map(|i| i.name.as_str())
    }

    pub fn produces(&self, item: &str) -> bool {
        self.results.iter().any(|r| r.name == item)
    }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct ItemSpec {
    pub name: String,
    #[serde(default = "default_stack_size")]
    pub stack_size: u32,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_stack_size() -> u32 {
    1
}

impl<'de> Deserialize<'de> for ItemSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        match value {
            Value::Number(number) => {
                let stack_size = number
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or_else(|| de::Error::custom("invalid item stack size"))?;
                Ok(ItemSpec {
                    name: String::new(),
                    stack_size,
                    extra: Map::new(),
                })
            }
            Value::Object(mut object) => {
                let name = take_string(&mut object, "name").unwrap_or_default();
                let stack_size =
                    take_u32(&mut object, "stack_size").unwrap_or_else(default_stack_size);
                Ok(ItemSpec {
                    name,
                    stack_size,
                    extra: object,
                })
            }
            _ => Err(de::Error::custom(
                "item spec must be a stack_size number or an object",
            )),
        }
    }
}

/// Research bonus totals and per-level deltas.  The on-disk catalog may keep
/// either a flat `{ "laboratory-speed": 6.0 }` map or nested entries with
/// `total`/`deltas`; both normalize here.
#[derive(Debug, Clone, Serialize, Default, PartialEq)]
pub struct ResearchBonuses {
    pub totals: HashMap<String, f64>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub deltas: HashMap<String, Vec<f64>>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub levels: HashMap<String, u32>,
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

impl ResearchBonuses {
    pub fn total(&self, name: &str) -> Option<f64> {
        self.totals.get(name).copied()
    }

    pub fn level(&self, name: &str) -> Option<u32> {
        self.levels.get(name).copied()
    }

    pub fn deltas(&self, name: &str) -> Option<&[f64]> {
        self.deltas.get(name).map(Vec::as_slice)
    }

    pub fn delta_sum(&self, name: &str) -> Option<f64> {
        self.deltas
            .get(name)
            .map(|values| values.iter().sum::<f64>())
    }

    pub fn insert_total(&mut self, name: impl Into<String>, total: f64) {
        self.totals.insert(name.into(), total);
    }
}

impl<'de> Deserialize<'de> for ResearchBonuses {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let mut bonuses = ResearchBonuses::default();
        let Value::Object(mut object) = value else {
            return Err(de::Error::custom("research_bonuses must be an object"));
        };

        // Explicit nested shape: { "totals": {...}, "deltas": {...}, "levels": {...} }.
        if let Some(Value::Object(totals)) = object.remove("totals") {
            for (name, value) in totals {
                if let Some(v) = value.as_f64() {
                    bonuses.totals.insert(name, v);
                }
            }
        }
        if let Some(Value::Object(deltas)) = object.remove("deltas") {
            for (name, value) in deltas {
                if let Ok(values) = serde_json::from_value::<Vec<f64>>(value) {
                    bonuses.deltas.insert(name, values);
                }
            }
        }
        if let Some(Value::Object(levels)) = object.remove("levels") {
            for (name, value) in levels {
                if let Some(level) = value.as_u64().and_then(|v| u32::try_from(v).ok()) {
                    bonuses.levels.insert(name, level);
                }
            }
        }
        if let Some(Value::Object(raw_deltas)) = object
            .remove("per_level")
            .or_else(|| object.remove("raw_deltas"))
            .or_else(|| object.remove("raw_per_level"))
        {
            for (name, value) in raw_deltas {
                if let Ok(values) = serde_json::from_value::<Vec<f64>>(value) {
                    bonuses.deltas.insert(name, values);
                }
            }
        }

        for (name, value) in object {
            match value {
                Value::Number(number) => {
                    if let Some(v) = number.as_f64() {
                        bonuses.totals.insert(name, v);
                    }
                }
                Value::Object(mut entry) => {
                    let total = take_f64(&mut entry, "total")
                        .or_else(|| take_f64(&mut entry, "total_modifier"))
                        .or_else(|| take_f64(&mut entry, "value"))
                        .or_else(|| take_f64(&mut entry, "bonus"))
                        .or_else(|| take_f64(&mut entry, "total_value"));
                    let level = take_u32(&mut entry, "level");
                    let deltas_value = entry
                        .remove("deltas")
                        .or_else(|| entry.remove("per_level"))
                        .or_else(|| entry.remove("per_level_deltas"))
                        .or_else(|| entry.remove("raw_deltas"))
                        .or_else(|| entry.remove("levels"));
                    let deltas = deltas_value.as_ref().and_then(parse_research_deltas);
                    if let Some(total) = total {
                        bonuses.totals.insert(name.clone(), total);
                    }
                    if let Some(deltas) = deltas {
                        if !bonuses.totals.contains_key(&name) {
                            bonuses.totals.insert(name.clone(), deltas.iter().sum());
                        }
                        bonuses.deltas.insert(name.clone(), deltas);
                    }
                    if let Some(level) = level {
                        bonuses.levels.insert(name.clone(), level);
                    }
                    if !entry.is_empty() {
                        bonuses.extra.insert(name, Value::Object(entry));
                    }
                }
                other => {
                    bonuses.extra.insert(name, other);
                }
            }
        }

        Ok(bonuses)
    }
}

fn parse_research_deltas(value: &Value) -> Option<Vec<f64>> {
    match value {
        Value::Array(items) => {
            if let Ok(flat) = serde_json::from_value::<Vec<f64>>(Value::Array(items.clone())) {
                return Some(flat);
            }
            let mut deltas = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::Number(number) => deltas.push(number.as_f64()?),
                    Value::Object(map) => {
                        if let Some(v) = map.get("modifier").and_then(Value::as_f64) {
                            deltas.push(v);
                        } else if let Some(v) = map.get("value").and_then(Value::as_f64) {
                            deltas.push(v);
                        } else if let Some(Value::Object(modifiers)) = map.get("modifiers") {
                            let sum: f64 = modifiers.values().filter_map(Value::as_f64).sum();
                            deltas.push(sum);
                        } else {
                            deltas.push(0.0);
                        }
                    }
                    _ => return None,
                }
            }
            Some(deltas)
        }
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Catalog {
    #[serde(default)]
    pub metadata: Metadata,
    #[serde(default, deserialize_with = "de_entity_map")]
    pub entities: HashMap<String, EntitySpec>,
    #[serde(default, deserialize_with = "de_module_map")]
    pub modules: HashMap<String, ModuleSpec>,
    #[serde(default, deserialize_with = "de_recipe_map")]
    pub recipes: HashMap<String, RecipeSpec>,
    #[serde(default, deserialize_with = "de_item_map")]
    pub items: HashMap<String, ItemSpec>,
    #[serde(default, deserialize_with = "de_research_bonuses")]
    pub research_bonuses: ResearchBonuses,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Error)]
pub enum CatalogError {
    #[error("failed to read {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid catalog JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("catalog validation failed: {}", .0.join("; "))]
    Validation(Vec<String>),
}

impl Catalog {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, CatalogError> {
        let path = path.as_ref();
        let text = fs::read_to_string(path).map_err(|source| CatalogError::Io {
            path: path.display().to_string(),
            source,
        })?;
        Self::from_json(&text)
    }

    pub fn from_json(text: &str) -> Result<Self, CatalogError> {
        Ok(serde_json::from_str(text)?)
    }

    pub fn entity(&self, name: &str) -> Option<&EntitySpec> {
        self.entities.get(name)
    }

    pub fn module(&self, name: &str) -> Option<&ModuleSpec> {
        self.modules.get(name)
    }

    pub fn recipe(&self, name: &str) -> Option<&RecipeSpec> {
        self.recipes.get(name)
    }

    pub fn item(&self, name: &str) -> Option<&ItemSpec> {
        self.items.get(name)
    }

    pub fn stack_size(&self, name: &str) -> Option<u32> {
        self.items.get(name).map(|item| item.stack_size)
    }

    pub fn research_bonus(&self, name: &str) -> Option<f64> {
        self.research_bonuses.total(name)
    }

    /// Structural validation of the catalog itself.
    pub fn validate(&self) -> Result<(), CatalogError> {
        let issues = self.structural_issues();
        if issues.is_empty() {
            Ok(())
        } else {
            Err(CatalogError::Validation(issues))
        }
    }

    pub fn structural_issues(&self) -> Vec<String> {
        let mut issues = Vec::new();
        if self.entities.is_empty() {
            issues.push("catalog contains no entities".to_string());
        }
        for (key, entity) in &self.entities {
            if entity.name.is_empty() {
                issues.push(format!("entity '{key}' has an empty name"));
            }
            if !entity.fluid_boxes.is_empty() {
                for (i, fluid_box) in entity.fluid_boxes.iter().enumerate() {
                    for (j, connection) in fluid_box.pipe_connections.iter().enumerate() {
                        if !connection.position.is_finite() {
                            issues.push(format!(
                                "entity '{}' fluid box {} connection {} has non-finite position",
                                key, i, j
                            ));
                        }
                        if !is_valid_direction(connection.direction) {
                            issues.push(format!(
                                "entity '{}' fluid box {} connection {} has invalid direction {}",
                                key, i, j, connection.direction
                            ));
                        }
                    }
                }
            }
            if entity.profile.iter().any(|v| !v.is_finite() || *v < 0.0) {
                issues.push(format!("entity '{key}' has invalid beacon profile values"));
            }
        }
        for (key, recipe) in &self.recipes {
            if recipe.name.is_empty() {
                issues.push(format!("recipe '{key}' has an empty name"));
            }
            for ingredient in &recipe.ingredients {
                if ingredient.name.is_empty() || !ingredient.amount.is_finite() {
                    issues.push(format!("recipe '{key}' has an invalid ingredient"));
                }
            }
            for result in &recipe.results {
                if result.name.is_empty() || result.amount.map(|a| !a.is_finite()).unwrap_or(false)
                {
                    issues.push(format!("recipe '{key}' has an invalid result"));
                }
            }
        }
        for (key, module) in &self.modules {
            let effects = module.effects;
            if !effects.speed.is_finite()
                || !effects.productivity.is_finite()
                || !effects.consumption.is_finite()
            {
                issues.push(format!("module '{key}' has non-finite effects"));
            }
        }
        for (key, item) in &self.items {
            if item.name.is_empty() {
                issues.push(format!("item '{key}' has an empty name"));
            }
            if item.stack_size == 0 {
                issues.push(format!("item '{key}' has stack_size 0"));
            }
        }
        issues
    }

    pub fn validate_contract(&self, contract: &BenchmarkContract) -> Result<(), CatalogError> {
        let issues = self.contract_issues(contract);
        if issues.is_empty() {
            Ok(())
        } else {
            Err(CatalogError::Validation(issues))
        }
    }

    pub fn validate_against_contract(
        &self,
        contract: &BenchmarkContract,
    ) -> Result<(), CatalogError> {
        self.validate_contract(contract)
    }

    pub fn contract_issues(&self, contract: &BenchmarkContract) -> Vec<String> {
        let mut issues = self.structural_issues();

        let expected_version = contract.factorio_version.as_deref().unwrap_or_default();
        if !expected_version.is_empty()
            && !self.metadata.factorio_version.is_empty()
            && self.metadata.factorio_version != expected_version
        {
            issues.push(format!(
                "metadata.factorio_version '{}' does not match contract '{}'",
                self.metadata.factorio_version, expected_version
            ));
        }
        if contract.mods_policy.base_only == Some(true) && !self.metadata.base_only {
            issues.push("metadata.base_only must be true for a base-only contract".to_string());
        }

        let constraints = &contract.technology_constraints;
        for entity in constraints
            .allowed_production_entities
            .iter()
            .chain(constraints.allowed_power_entities.iter())
            .chain(constraints.allowed_transport_entities.iter())
        {
            if !self.entities.contains_key(entity) {
                issues.push(format!("contract entity '{entity}' missing from catalog"));
            }
        }

        for module in &constraints.allowed_modules {
            if !self.modules.contains_key(module) {
                issues.push(format!("contract module '{module}' missing from catalog"));
            }
        }

        for (name, expected) in &constraints.research_bonuses {
            // Contract values specify the researched level for each bonus;
            // older/flat catalogs may only carry the total, so fall back to
            // comparing the total when no level is present.
            if let Some(level) = self.research_bonuses.level(name) {
                if (level as f64 - *expected).abs() > 1e-6 {
                    issues.push(format!(
                        "research bonus '{name}' level {level} does not match contract {expected}"
                    ));
                }
            } else {
                match self.research_bonuses.total(name) {
                    Some(actual) if (actual - *expected).abs() <= 1e-6 => {}
                    Some(actual) => issues.push(format!(
                        "research bonus '{name}' total {actual} does not match contract {expected}"
                    )),
                    None => issues.push(format!("research bonus '{name}' missing from catalog")),
                }
            }
        }

        let mut referenced_items: Vec<&str> = Vec::new();
        for pack in &contract.outputs.produced_science_packs {
            referenced_items.push(pack.as_str());
            if !self.items.contains_key(pack) {
                issues.push(format!("science pack '{pack}' missing from catalog items"));
            }
            if !self.recipes.values().any(|r| r.produces(pack)) {
                issues.push(format!("science pack '{pack}' has no producing recipe"));
            }
        }
        for pack in &contract.outputs.consumed_science_packs {
            referenced_items.push(pack.as_str());
            if !self.items.contains_key(pack) && !self.recipes.values().any(|r| r.produces(pack)) {
                issues.push(format!("science pack '{pack}' missing from catalog items"));
            }
        }
        for input in contract
            .inputs
            .values()
            .chain(contract.input_groups.values())
            .flatten()
        {
            referenced_items.push(input.as_str());
            let known_item = self.items.contains_key(input);
            let known_in_recipe = self
                .recipes
                .values()
                .any(|r| r.produces(input) || r.ingredient_names().any(|n| n == input));
            if !known_item && !known_in_recipe {
                issues.push(format!(
                    "contract input '{input}' is not present in items or any recipe"
                ));
            }
        }
        // Avoid duplicate issue lines if a pack appears in both produced/consumed.
        referenced_items.sort_unstable();
        referenced_items.dedup();
        issues.dedup();
        issues
    }

    pub fn load_and_validate_contract(
        catalog_path: impl AsRef<Path>,
        contract: &BenchmarkContract,
    ) -> Result<Self, CatalogError> {
        let catalog = Self::load(catalog_path)?;
        catalog.validate_contract(contract)?;
        Ok(catalog)
    }
}

// ---------------------------------------------------------------------------
// Benchmark contract
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ModsPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_only: Option<bool>,
    #[serde(default)]
    pub disabled_official_mods: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_benchmark_mod: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OutputsSpec {
    #[serde(default)]
    pub produced_science_packs: Vec<String>,
    #[serde(default)]
    pub consumed_science_packs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub benchmark_technology: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TechnologyConstraints {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_module_tier: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mandatory_prod2_in_eligible_machines_and_labs: Option<bool>,
    #[serde(default)]
    pub allowed_modules: Vec<String>,
    #[serde(default)]
    pub allowed_production_entities: Vec<String>,
    #[serde(default)]
    pub allowed_power_entities: Vec<String>,
    #[serde(default)]
    pub allowed_transport_entities: Vec<String>,
    #[serde(default)]
    pub research_bonuses: HashMap<String, f64>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StampabilitySpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rectangular_footprint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rail_grid_alignment: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_logistic_zone_gap_tiles_between_adjacent_stamps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub construction_zone_overlap_allowed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal_substation_coverage_required: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_power_cannot_supply_stamp_machines: Option<bool>,
    #[serde(default)]
    pub validation_tiling: Vec<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub area_definition: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BenchmarkContract {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub factorio_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub factorio_binary: Option<String>,
    #[serde(default)]
    pub mods_policy: ModsPolicy,
    #[serde(default)]
    pub inputs: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub input_groups: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub outputs: OutputsSpec,
    #[serde(default)]
    pub technology_constraints: TechnologyConstraints,
    #[serde(default)]
    pub stampability: StampabilitySpec,
    #[serde(default)]
    pub objectives: Vec<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl BenchmarkContract {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, CatalogError> {
        let path = path.as_ref();
        let text = fs::read_to_string(path).map_err(|source| CatalogError::Io {
            path: path.display().to_string(),
            source,
        })?;
        Ok(serde_json::from_str(&text)?)
    }

    pub fn from_json(text: &str) -> Result<Self, CatalogError> {
        Ok(serde_json::from_str(text)?)
    }
}

// ---------------------------------------------------------------------------
// Deserialization helpers
// ---------------------------------------------------------------------------

trait CatalogNamed {
    fn set_catalog_name(&mut self, name: String);
    fn catalog_name(&self) -> &str;
}

impl CatalogNamed for EntitySpec {
    fn set_catalog_name(&mut self, name: String) {
        if self.name.is_empty() {
            self.name = name;
        }
    }
    fn catalog_name(&self) -> &str {
        &self.name
    }
}

impl CatalogNamed for ModuleSpec {
    fn set_catalog_name(&mut self, name: String) {
        if self.name.is_empty() {
            self.name = name;
        }
    }
    fn catalog_name(&self) -> &str {
        &self.name
    }
}

impl CatalogNamed for RecipeSpec {
    fn set_catalog_name(&mut self, name: String) {
        if self.name.is_empty() {
            self.name = name;
        }
    }
    fn catalog_name(&self) -> &str {
        &self.name
    }
}

impl CatalogNamed for ItemSpec {
    fn set_catalog_name(&mut self, name: String) {
        if self.name.is_empty() {
            self.name = name;
        }
    }
    fn catalog_name(&self) -> &str {
        &self.name
    }
}

fn deserialize_named_map<'de, D, T>(deserializer: D) -> Result<HashMap<String, T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + CatalogNamed,
{
    let value = Value::deserialize(deserializer)?;
    let mut result = HashMap::new();
    match value {
        Value::Null => {}
        Value::Object(map) => {
            for (key, value) in map {
                let mut item: T = serde_json::from_value(value).map_err(de::Error::custom)?;
                item.set_catalog_name(key.clone());
                result.insert(key, item);
            }
        }
        Value::Array(values) => {
            for value in values {
                let mut item: T = serde_json::from_value(value).map_err(de::Error::custom)?;
                let name = item.catalog_name().to_string();
                if name.is_empty() {
                    return Err(de::Error::custom(
                        "array catalog entry is missing a name field",
                    ));
                }
                item.set_catalog_name(name.clone());
                result.insert(name, item);
            }
        }
        _ => {
            return Err(de::Error::custom(
                "expected a map or array of catalog entries",
            ))
        }
    }
    Ok(result)
}

fn de_entity_map<'de, D>(deserializer: D) -> Result<HashMap<String, EntitySpec>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_named_map(deserializer)
}

fn de_module_map<'de, D>(deserializer: D) -> Result<HashMap<String, ModuleSpec>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_named_map(deserializer)
}

fn de_recipe_map<'de, D>(deserializer: D) -> Result<HashMap<String, RecipeSpec>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_named_map(deserializer)
}

fn de_item_map<'de, D>(deserializer: D) -> Result<HashMap<String, ItemSpec>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_named_map(deserializer)
}

fn de_research_bonuses<'de, D>(deserializer: D) -> Result<ResearchBonuses, D::Error>
where
    D: Deserializer<'de>,
{
    ResearchBonuses::deserialize(deserializer)
}

fn de_direction<'de, D>(deserializer: D) -> Result<Direction, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Null => Ok(0),
        Value::Number(number) => {
            let raw = number
                .as_i64()
                .ok_or_else(|| de::Error::custom("invalid direction number"))?;
            let normalized = normalize_direction(raw as i32);
            Ok(normalized)
        }
        Value::String(text) => {
            let lower = text.to_ascii_lowercase();
            let direction = match lower.as_str() {
                "north" => DIRECTION_NORTH,
                "northeast" => 2,
                "east" => DIRECTION_EAST,
                "southeast" => 6,
                "south" => DIRECTION_SOUTH,
                "southwest" => 10,
                "west" => DIRECTION_WEST,
                "northwest" => 14,
                _ => {
                    let parsed: i64 = text
                        .parse()
                        .map_err(|_| de::Error::custom("invalid direction string"))?;
                    normalize_direction(parsed as i32)
                }
            };
            Ok(direction)
        }
        _ => Err(de::Error::custom("direction must be a number or string")),
    }
}

fn de_string_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Null => Ok(Vec::new()),
        Value::String(text) => Ok(vec![text]),
        Value::Array(values) => {
            let mut result = Vec::new();
            for value in values {
                match value {
                    Value::String(s) => result.push(s),
                    other => result.push(other.to_string()),
                }
            }
            Ok(result)
        }
        Value::Object(map) => Ok(map
            .into_iter()
            .filter(|(_, value)| value.as_bool() != Some(false))
            .map(|(key, _)| key)
            .collect()),
        _ => Err(de::Error::custom("expected a list of strings")),
    }
}

fn de_f64_vec<'de, D>(deserializer: D) -> Result<Vec<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Null => Ok(Vec::new()),
        other => serde_json::from_value(other).map_err(de::Error::custom),
    }
}

fn de_vec2_vec<'de, D>(deserializer: D) -> Result<Vec<Vec2>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Null => Ok(Vec::new()),
        Value::Object(map) => {
            // Accept map keyed by index as well as a list.
            let mut pairs: Vec<(i64, Value)> = map
                .into_iter()
                .map(|(key, value)| {
                    let index = key.parse::<i64>().unwrap_or(i64::MAX);
                    (index, value)
                })
                .collect();
            pairs.sort_by_key(|(index, _)| *index);
            let mut result = Vec::new();
            for (_, value) in pairs {
                result.push(serde_json::from_value(value).map_err(de::Error::custom)?);
            }
            Ok(result)
        }
        other => serde_json::from_value(other).map_err(de::Error::custom),
    }
}

fn de_pipe_connections<'de, D>(deserializer: D) -> Result<Vec<PipeConnection>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Null => Ok(Vec::new()),
        Value::Array(values) => {
            let mut result = Vec::new();
            for value in values {
                result.push(serde_json::from_value(value).map_err(de::Error::custom)?);
            }
            Ok(result)
        }
        Value::Object(map) => {
            let mut pairs: Vec<(i64, Value)> = map
                .into_iter()
                .map(|(key, value)| (key.parse::<i64>().unwrap_or(i64::MAX), value))
                .collect();
            pairs.sort_by_key(|(index, _)| *index);
            let mut result = Vec::new();
            for (_, value) in pairs {
                result.push(serde_json::from_value(value).map_err(de::Error::custom)?);
            }
            Ok(result)
        }
        _ => Err(de::Error::custom(
            "pipe_connections must be a list or map of connections",
        )),
    }
}

fn de_fluid_boxes<'de, D>(deserializer: D) -> Result<Vec<FluidBox>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Null => Ok(Vec::new()),
        Value::Array(values) => {
            let mut result = Vec::new();
            for value in values {
                result.push(serde_json::from_value(value).map_err(de::Error::custom)?);
            }
            Ok(result)
        }
        Value::Object(map) => {
            let mut pairs: Vec<(i64, Value)> = map
                .into_iter()
                .map(|(key, value)| {
                    let index = key.parse::<i64>().unwrap_or(i64::MAX);
                    (index, value)
                })
                .collect();
            pairs.sort_by_key(|(index, _)| *index);
            let mut result = Vec::new();
            for (_, value) in pairs {
                let mut fluid_box: FluidBox =
                    serde_json::from_value(value).map_err(de::Error::custom)?;
                if fluid_box.index.is_none() {
                    fluid_box.index = Some(result.len() as u32 + 1);
                }
                result.push(fluid_box);
            }
            Ok(result)
        }
        _ => Err(de::Error::custom(
            "fluid_boxes must be a list or map of fluid boxes",
        )),
    }
}

fn take_string(object: &mut Map<String, Value>, key: &str) -> Option<String> {
    match object.remove(key) {
        Some(Value::String(text)) => Some(text),
        Some(Value::Null) | None => None,
        Some(other) => Some(other.to_string()),
    }
}

fn take_u32(object: &mut Map<String, Value>, key: &str) -> Option<u32> {
    match object.remove(key) {
        Some(Value::Number(number)) => number
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .or_else(|| number.as_f64().map(|v| v.round() as u32)),
        Some(Value::String(text)) => text.parse::<u32>().ok(),
        _ => None,
    }
}

fn take_f64(object: &mut Map<String, Value>, key: &str) -> Option<f64> {
    match object.remove(key) {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.parse::<f64>().ok(),
        _ => None,
    }
}

impl fmt::Display for Vec2 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({}, {})", self.x, self.y)
    }
}
