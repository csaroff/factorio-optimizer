//! Factorio 2.0/2.1 blueprint string codec and builder helpers.
//!
//! Wire format: ASCII `'0'` followed by standard base64 of a zlib-compressed
//! UTF-8 JSON document.  The JSON root is either `{"blueprint": {...}}` or
//! `{"blueprint_book": {...}}`.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use base64::Engine as _;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

use crate::catalog::{is_valid_direction, normalize_direction, rotate_direction, Direction, Vec2};

/// Factorio blueprint position (alias to the shared 2D vector type).
pub type Position = Vec2;
pub type GridSize = Vec2;

/// Pack a Factorio version into the integer used in blueprint JSON.
pub const fn pack_factorio_version(major: u32, minor: u32, patch: u32) -> u64 {
    ((major as u64) << 48) | ((minor as u64) << 32) | ((patch as u64) << 16)
}

pub const FACTORIO_2_0_0_VERSION: u64 = pack_factorio_version(2, 0, 0);
pub const FACTORIO_2_1_0_VERSION: u64 = pack_factorio_version(2, 1, 0);
pub const FACTORIO_2_1_25_VERSION: u64 = pack_factorio_version(2, 1, 25);

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, Error)]
pub enum BlueprintError {
    #[error("blueprint string is empty")]
    Empty,
    #[error("unsupported blueprint version prefix '{0}' (expected '0')")]
    UnsupportedVersion(char),
    #[error("invalid base64 in blueprint string: {0}")]
    Base64(#[from] base64::DecodeError),
    #[error("invalid zlib payload: {0}")]
    Zlib(#[from] std::io::Error),
    #[error("blueprint payload is not valid UTF-8: {0}")]
    Utf8(#[from] std::string::FromUtf8Error),
    #[error("invalid blueprint JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported or missing blueprint root object")]
    UnsupportedRoot,
    #[error("invalid blueprint string encoding: {0}")]
    Encoding(String),
    #[error("blueprint validation failed: {}", .0.join("; "))]
    Validation(Vec<String>),
}

// ---------------------------------------------------------------------------
// Common blueprint value types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Color {
    #[serde(default)]
    pub r: f64,
    #[serde(default)]
    pub g: f64,
    #[serde(default)]
    pub b: f64,
    #[serde(default = "default_alpha")]
    pub a: f64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_alpha() -> f64 {
    1.0
}

/// Signal identifier used by icons and circuit/controller metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct SignalId {
    #[serde(
        rename = "type",
        alias = "signal_type",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub signal_type: Option<String>,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl SignalId {
    pub fn new(signal_type: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            signal_type: Some(signal_type.into()),
            name: name.into(),
            quality: None,
            extra: Map::new(),
        }
    }

    pub fn item(name: impl Into<String>) -> Self {
        Self::new("item", name)
    }

    pub fn fluid(name: impl Into<String>) -> Self {
        Self::new("fluid", name)
    }

    pub fn virtual_signal(name: impl Into<String>) -> Self {
        Self::new("virtual", name)
    }
}

/// Item stack identifier (`name` plus optional quality).
#[derive(Debug, Clone, Serialize, PartialEq, Default)]
pub struct ItemId {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ItemId {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            quality: None,
            extra: Map::new(),
        }
    }

    pub fn with_quality(mut self, quality: impl Into<String>) -> Self {
        self.quality = Some(quality.into());
        self
    }
}

impl<'de> Deserialize<'de> for ItemId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Name(String),
            Object {
                #[serde(default)]
                name: String,
                #[serde(default)]
                quality: Option<String>,
                #[serde(flatten)]
                extra: Map<String, Value>,
            },
        }

        match Repr::deserialize(deserializer)? {
            Repr::Name(name) => Ok(ItemId::new(name)),
            Repr::Object {
                name,
                quality,
                extra,
            } => Ok(ItemId {
                name,
                quality,
                extra,
            }),
        }
    }
}

impl From<&str> for ItemId {
    fn from(name: &str) -> Self {
        ItemId::new(name)
    }
}

impl From<String> for ItemId {
    fn from(name: String) -> Self {
        ItemId::new(name)
    }
}

// ---------------------------------------------------------------------------
// Factorio 2.0 insert plans
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct InventoryPlan {
    #[serde(default)]
    pub inventory: u32,
    #[serde(default)]
    pub stack: i32,
    #[serde(default)]
    pub count: u32,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct InsertPlanItems {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub in_inventory: Vec<InventoryPlan>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Factorio 2.0 BlueprintInsertPlan, used for module/robot/barrel requests.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct InsertPlan {
    #[serde(alias = "item", default)]
    pub id: ItemId,
    #[serde(default)]
    pub items: InsertPlanItems,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl InsertPlan {
    pub fn new(item: impl Into<ItemId>) -> Self {
        Self {
            id: item.into(),
            items: InsertPlanItems::default(),
            extra: Map::new(),
        }
    }

    pub fn with_inventory(mut self, inventory: u32, stack: i32, count: u32) -> Self {
        self.items.in_inventory.push(InventoryPlan {
            inventory,
            stack,
            count,
            extra: Map::new(),
        });
        self
    }
}

// ---------------------------------------------------------------------------
// Logistic sections & filters (2.0)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct LogisticFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<SignalId>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct LogisticSection {
    #[serde(default)]
    pub index: u32,
    #[serde(default)]
    pub filters: Vec<LogisticFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Factorio 2.0 request_filters object, containing logistic sections.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct RequestFilters {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<LogisticSection>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl RequestFilters {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_section(&mut self, section: LogisticSection) -> &mut Self {
        self.sections.push(section);
        self
    }
}

/// Generic entity filter entry (inserter/chest filters in 2.0 blueprints).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct EntityFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<SignalId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

// ---------------------------------------------------------------------------
// Tiles, icons, schedules, wires
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Tile {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub position: Position,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Icon {
    #[serde(default = "default_icon_index")]
    pub index: u32,
    #[serde(default)]
    pub signal: SignalId,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_icon_index() -> u32 {
    1
}

impl Default for Icon {
    fn default() -> Self {
        Self {
            index: 1,
            signal: SignalId::default(),
            extra: Map::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct WaitCondition {
    #[serde(rename = "type", default)]
    pub condition_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compare: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticks: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ScheduleRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub station: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wait_conditions: Vec<WaitCondition>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ScheduleLocomotive {
    #[serde(default)]
    pub entity_number: u32,
    #[serde(default)]
    pub position: Position,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct TrainSchedule {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub records: Vec<ScheduleRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locomotives: Vec<ScheduleLocomotive>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orientation: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<Position>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Blueprint schedule entry.  Factorio wraps the train schedule in a
/// `schedule` object inside the top-level `schedules` array.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct BlueprintSchedule {
    #[serde(default)]
    pub schedule: TrainSchedule,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Wire link: `[entity_a, connector_a, entity_b, connector_b]`.
pub type Wire = [u32; 4];

// ---------------------------------------------------------------------------
// Blueprint entity
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct BlueprintEntity {
    #[serde(default)]
    pub entity_number: u32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub position: Position,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<Direction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<InsertPlan>>,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub entity_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_priority: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_priority: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<ItemId>,
    #[serde(
        alias = "logistic_sections",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub request_filters: Option<RequestFilters>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_from_buffers: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub station: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_behavior: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bar: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_filters: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters: Option<Vec<EntityFilter>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connections: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub neighbours: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<Color>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player_description: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl BlueprintEntity {
    pub fn new(name: impl Into<String>, position: Position) -> Self {
        Self {
            name: name.into(),
            position,
            ..Self::default()
        }
    }

    pub fn at(name: impl Into<String>, x: f64, y: f64) -> Self {
        Self::new(name, Position::new(x, y))
    }

    pub fn with_number(mut self, entity_number: u32) -> Self {
        self.entity_number = entity_number;
        self
    }

    pub fn with_direction(mut self, direction: Direction) -> Self {
        self.direction = Some(normalize_direction(direction as i32));
        self
    }

    pub fn with_quality(mut self, quality: impl Into<String>) -> Self {
        self.quality = Some(quality.into());
        self
    }

    pub fn with_recipe(mut self, recipe: impl Into<String>) -> Self {
        self.recipe = Some(recipe.into());
        self
    }

    pub fn with_items(mut self, items: Vec<InsertPlan>) -> Self {
        self.items = Some(items);
        self
    }

    pub fn with_bar(mut self, bar: u32) -> Self {
        self.bar = Some(bar);
        self
    }

    pub fn with_request_filters(mut self, filters: RequestFilters) -> Self {
        self.request_filters = Some(filters);
        self
    }

    pub fn with_control_behavior(mut self, behavior: Value) -> Self {
        self.control_behavior = Some(behavior);
        self
    }

    /// Rotate the entity's facing direction by quarter turns (0 remains unset).
    pub fn rotate_quarter_turns(&mut self, quarter_turns: i32) {
        if quarter_turns.rem_euclid(4) == 0 {
            return;
        }
        let current = self.direction.unwrap_or(0);
        self.direction = Some(rotate_direction(current, quarter_turns));
    }

    pub fn translated(&self, delta: Position) -> Self {
        let mut copy = self.clone();
        copy.position = copy.position.add(delta);
        copy
    }
}

// ---------------------------------------------------------------------------
// Blueprint / Blueprint Book
// ---------------------------------------------------------------------------

fn default_blueprint_item() -> String {
    "blueprint".to_string()
}

fn default_blueprint_book_item() -> String {
    "blueprint-book".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Blueprint {
    #[serde(default = "default_blueprint_item")]
    pub item: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_color: Option<Color>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub icons: Vec<Icon>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entities: Vec<BlueprintEntity>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiles: Vec<Tile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schedules: Vec<BlueprintSchedule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wires: Vec<Wire>,
    #[serde(default)]
    pub version: u64,
    #[serde(
        rename = "snap-to-grid",
        alias = "snap_to_grid",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub snap_to_grid: Option<GridSize>,
    #[serde(
        rename = "absolute-snapping",
        alias = "absolute_snapping",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub absolute_snapping: Option<bool>,
    #[serde(
        rename = "position-relative-to-grid",
        alias = "position_relative_to_grid",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub position_relative_to_grid: Option<Position>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Blueprint {
    fn default() -> Self {
        Self {
            item: default_blueprint_item(),
            label: None,
            label_color: None,
            description: None,
            icons: Vec::new(),
            entities: Vec::new(),
            tiles: Vec::new(),
            schedules: Vec::new(),
            wires: Vec::new(),
            version: FACTORIO_2_1_25_VERSION,
            snap_to_grid: None,
            absolute_snapping: None,
            position_relative_to_grid: None,
            extra: Map::new(),
        }
    }
}

impl Blueprint {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_label(label: impl Into<String>) -> Self {
        Self {
            label: Some(label.into()),
            ..Self::default()
        }
    }

    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn version(mut self, version: u64) -> Self {
        self.version = version;
        self
    }

    pub fn add_icon(mut self, signal: SignalId) -> Self {
        let index = self.icons.len() as u32 + 1;
        self.icons.push(Icon {
            index,
            signal,
            extra: Map::new(),
        });
        self
    }

    pub fn snapshot_to_grid(mut self, x: f64, y: f64) -> Self {
        self.snap_to_grid = Some(Position::new(x, y));
        self
    }

    pub fn absolute_snapping(mut self, enabled: bool) -> Self {
        self.absolute_snapping = Some(enabled);
        self
    }

    pub fn builder() -> BlueprintBuilder {
        BlueprintBuilder::new()
    }

    pub fn next_entity_number(&self) -> u32 {
        self.entities
            .iter()
            .map(|entity| entity.entity_number)
            .max()
            .unwrap_or(0)
            .saturating_add(1)
    }

    pub fn entity(&self, entity_number: u32) -> Option<&BlueprintEntity> {
        self.entities
            .iter()
            .find(|entity| entity.entity_number == entity_number)
    }

    pub fn entity_mut(&mut self, entity_number: u32) -> Option<&mut BlueprintEntity> {
        self.entities
            .iter_mut()
            .find(|entity| entity.entity_number == entity_number)
    }

    pub fn push_entity(&mut self, mut entity: BlueprintEntity) -> u32 {
        if entity.entity_number == 0 {
            entity.entity_number = self.next_entity_number();
        }
        let number = entity.entity_number;
        self.entities.push(entity);
        number
    }

    pub fn add_entity(&mut self, entity: BlueprintEntity) -> &mut Self {
        self.push_entity(entity);
        self
    }

    pub fn add_entity_named(&mut self, name: impl Into<String>, position: Position) -> u32 {
        self.push_entity(BlueprintEntity::new(name, position))
    }

    pub fn add_tile(&mut self, name: impl Into<String>, position: Position) -> &mut Self {
        self.tiles.push(Tile {
            name: name.into(),
            position,
            extra: Map::new(),
        });
        self
    }

    pub fn add_wire(&mut self, wire: Wire) -> &mut Self {
        self.wires.push(wire);
        self
    }

    pub fn add_schedule(&mut self, schedule: BlueprintSchedule) -> &mut Self {
        self.schedules.push(schedule);
        self
    }

    /// Translate every world-space coordinate in the blueprint.
    pub fn translate(&mut self, delta: Position) {
        for entity in &mut self.entities {
            entity.position = entity.position.add(delta);
        }
        for tile in &mut self.tiles {
            tile.position = tile.position.add(delta);
        }
        for schedule in &mut self.schedules {
            if let Some(position) = &mut schedule.schedule.position {
                *position = position.add(delta);
            }
            for locomotive in &mut schedule.schedule.locomotives {
                locomotive.position = locomotive.position.add(delta);
            }
        }
    }

    pub fn translated(&self, delta: Position) -> Self {
        let mut copy = self.clone();
        copy.translate(delta);
        copy
    }

    /// Create a copy of this blueprint stamped at `offset`.
    pub fn stamp_at(&self, offset: Position) -> Self {
        self.translated(offset)
    }

    /// Stamp a copy of `template` into this blueprint, renumbering its
    /// entities/wires/schedule references so the result stays valid.
    pub fn merge_stamped(
        &mut self,
        template: &Blueprint,
        offset: Position,
    ) -> Result<(), BlueprintError> {
        let mut next_number = self.next_entity_number();
        let mut remap: HashMap<u32, u32> = HashMap::new();
        for entity in &template.entities {
            if entity.entity_number == 0 {
                return Err(BlueprintError::Validation(vec![
                    "template entity has entity_number 0".to_string(),
                ]));
            }
            if remap.contains_key(&entity.entity_number) {
                return Err(BlueprintError::Validation(vec![format!(
                    "template has duplicate entity_number {}",
                    entity.entity_number
                )]));
            }
            remap.insert(entity.entity_number, next_number);
            next_number = next_number.saturating_add(1);
        }

        for entity in &template.entities {
            let mut copy = entity.clone();
            copy.entity_number = remap[&entity.entity_number];
            copy.position = copy.position.add(offset);
            self.entities.push(copy);
        }
        for tile in &template.tiles {
            let mut copy = tile.clone();
            copy.position = copy.position.add(offset);
            self.tiles.push(copy);
        }
        for wire in &template.wires {
            let source = remap.get(&wire[0]).copied().ok_or_else(|| {
                BlueprintError::Validation(vec![format!(
                    "wire references missing entity {}",
                    wire[0]
                )])
            })?;
            let target = remap.get(&wire[2]).copied().ok_or_else(|| {
                BlueprintError::Validation(vec![format!(
                    "wire references missing entity {}",
                    wire[2]
                )])
            })?;
            self.wires.push([source, wire[1], target, wire[3]]);
        }
        for schedule in &template.schedules {
            let mut copy = schedule.clone();
            if let Some(position) = &mut copy.schedule.position {
                *position = position.add(offset);
            }
            for locomotive in &mut copy.schedule.locomotives {
                locomotive.position = locomotive.position.add(offset);
                if let Some(mapped) = remap.get(&locomotive.entity_number) {
                    locomotive.entity_number = *mapped;
                }
            }
            self.schedules.push(copy);
        }
        if self.icons.is_empty() && !template.icons.is_empty() {
            self.icons = template.icons.clone();
        }
        Ok(())
    }

    /// Rotate entity positions/directions and tile positions around `pivot`.
    pub fn rotate_quarter_turns_around(&mut self, pivot: Position, quarter_turns: i32) {
        for entity in &mut self.entities {
            entity.position = entity.position.rotated_around(pivot, quarter_turns);
            entity.rotate_quarter_turns(quarter_turns);
        }
        for tile in &mut self.tiles {
            tile.position = tile.position.rotated_around(pivot, quarter_turns);
        }
        for schedule in &mut self.schedules {
            if let Some(position) = &mut schedule.schedule.position {
                *position = position.rotated_around(pivot, quarter_turns);
            }
            if let Some(orientation) = &mut schedule.schedule.orientation {
                let turns = quarter_turns.rem_euclid(4) as f64;
                *orientation = (*orientation + turns * std::f64::consts::FRAC_PI_2)
                    .rem_euclid(std::f64::consts::TAU);
            }
            for locomotive in &mut schedule.schedule.locomotives {
                locomotive.position = locomotive.position.rotated_around(pivot, quarter_turns);
            }
        }
    }

    pub fn rotate_quarter_turns(&mut self, quarter_turns: i32) {
        self.rotate_quarter_turns_around(Position::ZERO, quarter_turns);
    }

    pub fn rotated_quarter_turns(&self, pivot: Position, quarter_turns: i32) -> Self {
        let mut copy = self.clone();
        copy.rotate_quarter_turns_around(pivot, quarter_turns);
        copy
    }

    pub fn issues(&self) -> Vec<String> {
        let mut issues = Vec::new();
        let mut seen = HashSet::new();
        for entity in &self.entities {
            if entity.entity_number == 0 {
                issues.push("entity has entity_number 0".to_string());
            } else if !seen.insert(entity.entity_number) {
                issues.push(format!("duplicate entity_number {}", entity.entity_number));
            }
            if entity.name.is_empty() {
                issues.push(format!("entity {} has an empty name", entity.entity_number));
            }
            if !entity.position.is_finite() {
                issues.push(format!(
                    "entity {} has a non-finite position",
                    entity.entity_number
                ));
            }
            if let Some(direction) = entity.direction {
                if !is_valid_direction(direction) {
                    issues.push(format!(
                        "entity {} has invalid direction {}",
                        entity.entity_number, direction
                    ));
                }
            }
        }
        for tile in &self.tiles {
            if tile.name.is_empty() {
                issues.push("tile has an empty name".to_string());
            }
            if !tile.position.is_finite() {
                issues.push("tile has a non-finite position".to_string());
            }
        }
        for wire in &self.wires {
            if !seen.contains(&wire[0]) || !seen.contains(&wire[2]) {
                issues.push(format!("wire references missing entity: {:?}", wire));
            }
        }
        for schedule in &self.schedules {
            for locomotive in &schedule.schedule.locomotives {
                if locomotive.entity_number != 0 && !seen.contains(&locomotive.entity_number) {
                    issues.push(format!(
                        "schedule references missing entity {}",
                        locomotive.entity_number
                    ));
                }
                if !locomotive.position.is_finite() {
                    issues.push("schedule locomotive has a non-finite position".to_string());
                }
            }
        }
        issues
    }

    pub fn validate(&self) -> Result<(), BlueprintError> {
        let issues = self.issues();
        if issues.is_empty() {
            Ok(())
        } else {
            Err(BlueprintError::Validation(issues))
        }
    }

    pub fn encode(&self) -> String {
        encode_blueprint(self)
    }

    pub fn decode(text: &str) -> Result<Self, BlueprintError> {
        decode_blueprint(text)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BlueprintBookEntry {
    #[serde(default)]
    pub index: u32,
    #[serde(default)]
    pub blueprint: Blueprint,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for BlueprintBookEntry {
    fn default() -> Self {
        Self {
            index: 0,
            blueprint: Blueprint::default(),
            extra: Map::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BlueprintBook {
    #[serde(default = "default_blueprint_book_item")]
    pub item: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_color: Option<Color>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub icons: Vec<Icon>,
    #[serde(default)]
    pub blueprints: Vec<BlueprintBookEntry>,
    #[serde(default)]
    pub active_index: u32,
    #[serde(default)]
    pub version: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for BlueprintBook {
    fn default() -> Self {
        Self {
            item: default_blueprint_book_item(),
            label: None,
            label_color: None,
            description: None,
            icons: Vec::new(),
            blueprints: Vec::new(),
            active_index: 0,
            version: FACTORIO_2_1_25_VERSION,
            extra: Map::new(),
        }
    }
}

impl BlueprintBook {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_label(label: impl Into<String>) -> Self {
        Self {
            label: Some(label.into()),
            ..Self::default()
        }
    }

    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn active_index(mut self, index: u32) -> Self {
        self.active_index = index;
        self
    }

    pub fn add_icon(mut self, signal: SignalId) -> Self {
        let index = self.icons.len() as u32 + 1;
        self.icons.push(Icon {
            index,
            signal,
            extra: Map::new(),
        });
        self
    }

    pub fn builder() -> BlueprintBookBuilder {
        BlueprintBookBuilder::new()
    }

    pub fn add_blueprint(&mut self, blueprint: Blueprint) -> u32 {
        let next_index = self
            .blueprints
            .iter()
            .map(|entry| entry.index)
            .max()
            .map(|max| max.saturating_add(1))
            .unwrap_or(0);
        self.blueprints.push(BlueprintBookEntry {
            index: next_index,
            blueprint,
            extra: Map::new(),
        });
        next_index
    }

    pub fn push_blueprint(&mut self, blueprint: Blueprint) -> u32 {
        self.add_blueprint(blueprint)
    }

    pub fn from_blueprints(
        label: impl Into<String>,
        blueprints: impl IntoIterator<Item = Blueprint>,
    ) -> Self {
        let mut book = Self::with_label(label);
        for blueprint in blueprints {
            book.add_blueprint(blueprint);
        }
        book
    }

    pub fn issues(&self) -> Vec<String> {
        let mut issues = Vec::new();
        for entry in &self.blueprints {
            for issue in entry.blueprint.issues() {
                issues.push(format!("blueprint {}: {}", entry.index, issue));
            }
        }
        issues
    }

    pub fn validate(&self) -> Result<(), BlueprintError> {
        let issues = self.issues();
        if issues.is_empty() {
            Ok(())
        } else {
            Err(BlueprintError::Validation(issues))
        }
    }

    pub fn encode(&self) -> String {
        encode_blueprint_book(self)
    }

    pub fn decode(text: &str) -> Result<Self, BlueprintError> {
        decode_blueprint_book(text)
    }
}

// ---------------------------------------------------------------------------
// Builders
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct BlueprintBuilder {
    blueprint: Blueprint,
}

impl BlueprintBuilder {
    pub fn new() -> Self {
        Self {
            blueprint: Blueprint::new(),
        }
    }

    pub fn label(&mut self, label: impl Into<String>) -> &mut Self {
        self.blueprint.label = Some(label.into());
        self
    }

    pub fn description(&mut self, description: impl Into<String>) -> &mut Self {
        self.blueprint.description = Some(description.into());
        self
    }

    pub fn label_color(&mut self, color: Color) -> &mut Self {
        self.blueprint.label_color = Some(color);
        self
    }

    pub fn version(&mut self, version: u64) -> &mut Self {
        self.blueprint.version = version;
        self
    }

    pub fn icon(&mut self, signal: SignalId) -> &mut Self {
        let index = self.blueprint.icons.len() as u32 + 1;
        self.blueprint.icons.push(Icon {
            index,
            signal,
            extra: Map::new(),
        });
        self
    }

    pub fn snap_to_grid(&mut self, x: f64, y: f64) -> &mut Self {
        self.blueprint.snap_to_grid = Some(Position::new(x, y));
        self
    }

    pub fn absolute_snapping(&mut self, enabled: bool) -> &mut Self {
        self.blueprint.absolute_snapping = Some(enabled);
        self
    }

    pub fn position_relative_to_grid(&mut self, position: Position) -> &mut Self {
        self.blueprint.position_relative_to_grid = Some(position);
        self
    }

    pub fn push_entity(&mut self, entity: BlueprintEntity) -> u32 {
        self.blueprint.push_entity(entity)
    }

    pub fn add_entity(&mut self, entity: BlueprintEntity) -> &mut Self {
        self.blueprint.push_entity(entity);
        self
    }

    pub fn add_entity_named(&mut self, name: impl Into<String>, position: Position) -> u32 {
        self.blueprint.add_entity_named(name, position)
    }

    pub fn add_entity_at(&mut self, name: impl Into<String>, x: f64, y: f64) -> u32 {
        self.blueprint.add_entity_named(name, Position::new(x, y))
    }

    pub fn add_tile(&mut self, name: impl Into<String>, position: Position) -> &mut Self {
        self.blueprint.add_tile(name, position);
        self
    }

    pub fn add_wire(&mut self, wire: Wire) -> &mut Self {
        self.blueprint.add_wire(wire);
        self
    }

    pub fn add_schedule(&mut self, schedule: BlueprintSchedule) -> &mut Self {
        self.blueprint.add_schedule(schedule);
        self
    }

    pub fn stamp_at(
        &mut self,
        template: &Blueprint,
        offset: Position,
    ) -> Result<&mut Self, BlueprintError> {
        self.blueprint.merge_stamped(template, offset)?;
        Ok(self)
    }

    pub fn build(&mut self) -> Blueprint {
        std::mem::take(&mut self.blueprint)
    }
}

#[derive(Debug, Clone, Default)]
pub struct BlueprintBookBuilder {
    book: BlueprintBook,
}

impl BlueprintBookBuilder {
    pub fn new() -> Self {
        Self {
            book: BlueprintBook::new(),
        }
    }

    pub fn label(&mut self, label: impl Into<String>) -> &mut Self {
        self.book.label = Some(label.into());
        self
    }

    pub fn description(&mut self, description: impl Into<String>) -> &mut Self {
        self.book.description = Some(description.into());
        self
    }

    pub fn version(&mut self, version: u64) -> &mut Self {
        self.book.version = version;
        self
    }

    pub fn active_index(&mut self, index: u32) -> &mut Self {
        self.book.active_index = index;
        self
    }

    pub fn icon(&mut self, signal: SignalId) -> &mut Self {
        let index = self.book.icons.len() as u32 + 1;
        self.book.icons.push(Icon {
            index,
            signal,
            extra: Map::new(),
        });
        self
    }

    pub fn add_blueprint(&mut self, blueprint: Blueprint) -> &mut Self {
        self.book.add_blueprint(blueprint);
        self
    }

    pub fn add_labeled_blueprint(
        &mut self,
        label: impl Into<String>,
        blueprint: Blueprint,
    ) -> &mut Self {
        let mut blueprint = blueprint;
        blueprint.label = Some(label.into());
        self.book.add_blueprint(blueprint);
        self
    }

    pub fn build(&mut self) -> BlueprintBook {
        std::mem::take(&mut self.book)
    }
}

// ---------------------------------------------------------------------------
// Codec
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum BlueprintOrBook {
    Blueprint(Blueprint),
    BlueprintBook(BlueprintBook),
}

impl BlueprintOrBook {
    pub fn encode(&self) -> String {
        match self {
            BlueprintOrBook::Blueprint(blueprint) => encode_blueprint(blueprint),
            BlueprintOrBook::BlueprintBook(book) => encode_blueprint_book(book),
        }
    }

    pub fn decode(text: &str) -> Result<Self, BlueprintError> {
        decode_blueprint_string(text)
    }

    pub fn validate(&self) -> Result<(), BlueprintError> {
        match self {
            BlueprintOrBook::Blueprint(blueprint) => blueprint.validate(),
            BlueprintOrBook::BlueprintBook(book) => book.validate(),
        }
    }
}

#[derive(Serialize)]
struct BlueprintRootRef<'a> {
    blueprint: &'a Blueprint,
}

#[derive(Serialize)]
struct BlueprintBookRootRef<'a> {
    blueprint_book: &'a BlueprintBook,
}

fn encode_json_root<T: Serialize>(root: &T) -> String {
    let json = serde_json::to_vec(root).expect("blueprint structures serialize to JSON");
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(&json)
        .expect("writing to an in-memory zlib encoder cannot fail");
    let compressed = encoder
        .finish()
        .expect("finishing an in-memory zlib encoder cannot fail");
    format!("0{}", STANDARD.encode(compressed))
}

pub fn encode_blueprint(blueprint: &Blueprint) -> String {
    encode_json_root(&BlueprintRootRef { blueprint })
}

pub fn encode_blueprint_book(book: &BlueprintBook) -> String {
    encode_json_root(&BlueprintBookRootRef {
        blueprint_book: book,
    })
}

fn decode_to_value(text: &str) -> Result<Value, BlueprintError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(BlueprintError::Empty);
    }
    let mut chars = trimmed.chars();
    let prefix = chars.next().unwrap();
    if prefix != '0' {
        return Err(BlueprintError::UnsupportedVersion(prefix));
    }
    let encoded = chars.as_str();
    if encoded.is_empty() {
        return Err(BlueprintError::Encoding(
            "missing base64 payload".to_string(),
        ));
    }
    let compressed = STANDARD
        .decode(encoded)
        .or_else(|_| STANDARD_NO_PAD.decode(encoded))?;
    let mut decoder = ZlibDecoder::new(compressed.as_slice());
    let mut json_bytes = Vec::new();
    decoder.read_to_end(&mut json_bytes)?;
    let json_text = String::from_utf8(json_bytes)?;
    Ok(serde_json::from_str(&json_text)?)
}

pub fn decode_blueprint_string(text: &str) -> Result<BlueprintOrBook, BlueprintError> {
    let value = decode_to_value(text)?;
    let object = value.as_object().ok_or(BlueprintError::UnsupportedRoot)?;
    let has_blueprint = object.contains_key("blueprint");
    let has_book = object.contains_key("blueprint_book");
    match (has_blueprint, has_book) {
        (true, false) => {
            let blueprint: Blueprint =
                serde_json::from_value(object.get("blueprint").cloned().unwrap())?;
            blueprint.validate()?;
            Ok(BlueprintOrBook::Blueprint(blueprint))
        }
        (false, true) => {
            let book: BlueprintBook =
                serde_json::from_value(object.get("blueprint_book").cloned().unwrap())?;
            book.validate()?;
            Ok(BlueprintOrBook::BlueprintBook(book))
        }
        _ => Err(BlueprintError::UnsupportedRoot),
    }
}

pub fn decode_blueprint(text: &str) -> Result<Blueprint, BlueprintError> {
    match decode_blueprint_string(text)? {
        BlueprintOrBook::Blueprint(blueprint) => Ok(blueprint),
        BlueprintOrBook::BlueprintBook(_) => Err(BlueprintError::Encoding(
            "expected a blueprint, found a blueprint book".to_string(),
        )),
    }
}

pub fn decode_blueprint_book(text: &str) -> Result<BlueprintBook, BlueprintError> {
    match decode_blueprint_string(text)? {
        BlueprintOrBook::BlueprintBook(book) => Ok(book),
        BlueprintOrBook::Blueprint(_) => Err(BlueprintError::Encoding(
            "expected a blueprint book, found a blueprint".to_string(),
        )),
    }
}

/// Convenience codec handle.
#[derive(Debug, Clone, Copy, Default)]
pub struct BlueprintCodec;

impl BlueprintCodec {
    pub fn encode(value: &BlueprintOrBook) -> String {
        value.encode()
    }

    pub fn decode(text: &str) -> Result<BlueprintOrBook, BlueprintError> {
        decode_blueprint_string(text)
    }
}
