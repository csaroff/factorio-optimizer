//! Free-form Factorio layout IR and exact incremental geometry/validity engine.
//!
//! * [`layout::Layout`]: slot-indexed SoA entity storage. Every entity has its own
//!   position, 16-way direction, recipe, modules, fluids and tag; the stamp size is
//!   a mutable variable. No rows, districts or templates.
//! * [`proto::ProtoTable`]: the minimal geometry descriptor table the engine needs.
//! * [`incremental::IncrementalLayout`]: exact collision, internal-only power,
//!   beacon influence, roboport 2x2-tiling separation and rail alignment, updated
//!   in O(affected) per mutation.
//! * [`reference::recompute_from_scratch`]: independent brute-force reference.
//! * [`fluid::analyze_fluids`]: port matching and fluid non-mixing.

pub mod fluid;
pub mod geometry;
pub mod incremental;
pub mod layout;
pub mod proto;
pub mod reference;
pub mod report;
pub mod spatial;

pub use fluid::verify_tiled_fluids;
pub use geometry::{Direction, Rect, EAST, NORTH, SOUTH, WEST};
pub use incremental::IncrementalLayout;
pub use layout::{EntityId, EntitySpec, Layout, LayoutError, Logistics, Modules, Net, NetKind};
pub use proto::{Effect, EntityProto, Layer, ProtoId, ProtoTable, Role};
pub use reference::recompute_from_scratch;
pub use report::Report;

#[cfg(test)]
mod tests;
