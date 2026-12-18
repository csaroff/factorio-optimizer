//! Factorio 2.1 prototype catalog and blueprint codec.
//!
//! - [`catalog`]: typed loading/validation of `data/catalog.json` plus the
//!   benchmark contract, and Factorio 2.0 16-way direction/box helpers.
//! - [`blueprint`]: Factorio 2.0/2.1 blueprint string encoder/decoder and
//!   builder/stamping helpers.

pub mod blueprint;
pub mod catalog;

pub use blueprint::{
    decode_blueprint, decode_blueprint_book, decode_blueprint_string, encode_blueprint,
    encode_blueprint_book, pack_factorio_version, Blueprint, BlueprintBook, BlueprintBookBuilder,
    BlueprintBookEntry, BlueprintBuilder, BlueprintCodec, BlueprintEntity, BlueprintError,
    BlueprintOrBook, BlueprintSchedule, Color, EntityFilter, Icon, InsertPlan, InventoryPlan,
    ItemId, LogisticFilter, LogisticSection, Position, RequestFilters, ScheduleLocomotive,
    ScheduleRecord, SignalId, Tile, TrainSchedule, WaitCondition, Wire, FACTORIO_2_0_0_VERSION,
    FACTORIO_2_1_0_VERSION, FACTORIO_2_1_25_VERSION,
};
pub use catalog::{
    direction_angle_radians, direction_vector, is_cardinal_direction, is_valid_direction,
    normalize_direction, opposite_direction, rotate_direction, rotate_direction_steps,
    rotate_point, BenchmarkContract, Box2, Catalog, CatalogError, Direction, EntitySpec, FluidBox,
    Metadata, ModuleEffects, ModuleSpec, PipeConnection, RecipeIngredient, RecipeProduct,
    RecipeSpec, ResearchBonuses, TechnologyConstraints, Vec2, DIRECTION_COUNT, DIRECTION_EAST,
    DIRECTION_NORTH, DIRECTION_SOUTH, DIRECTION_WEST,
};

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;
    use flate2::read::ZlibDecoder;
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use serde_json::json;
    use std::io::{Read, Write};

    // -----------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------

    fn pack_payload(json: &str) -> String {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(json.as_bytes()).unwrap();
        let compressed = encoder.finish().unwrap();
        format!("0{}", STANDARD.encode(compressed))
    }

    fn unpack_payload(text: &str) -> serde_json::Value {
        assert_eq!(&text[..1], "0");
        let compressed = STANDARD.decode(&text[1..]).unwrap();
        let mut decoder = ZlibDecoder::new(compressed.as_slice());
        let mut bytes = Vec::new();
        decoder.read_to_end(&mut bytes).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    // -----------------------------------------------------------------
    // Direction & box rotation
    // -----------------------------------------------------------------

    #[test]
    fn sixteen_way_direction_rotation_wraps_correctly() {
        for direction in 0..DIRECTION_COUNT {
            assert!(is_valid_direction(direction));
            assert_eq!(rotate_direction(direction, 4), direction);
            assert_eq!(rotate_direction(direction, -4), direction);
            assert_eq!(rotate_direction_steps(direction, 16), direction);
            assert_eq!(
                rotate_direction_steps(rotate_direction(direction, 1), -4),
                direction
            );
            let opposite = opposite_direction(direction);
            assert_eq!(rotate_direction(opposite, 2), direction);
            assert_eq!(opposite, normalize_direction(direction as i32 + 8));
        }
        assert!(!is_valid_direction(16));
        assert!(is_cardinal_direction(DIRECTION_NORTH));
        assert!(is_cardinal_direction(DIRECTION_EAST));
        assert!(!is_cardinal_direction(1));
        assert_eq!(rotate_direction(0, 1), 4);
        assert_eq!(rotate_direction(14, 1), 2);
    }

    #[test]
    fn direction_vectors_match_factorio_compass() {
        let north = direction_vector(DIRECTION_NORTH);
        assert!((north.x - 0.0).abs() < 1e-12);
        assert!((north.y + 1.0).abs() < 1e-12);

        let east = direction_vector(DIRECTION_EAST);
        assert!((east.x - 1.0).abs() < 1e-12);
        assert!((east.y - 0.0).abs() < 1e-12);

        let south = direction_vector(DIRECTION_SOUTH);
        assert!((south.x - 0.0).abs() < 1e-12);
        assert!((south.y - 1.0).abs() < 1e-12);

        let west = direction_vector(DIRECTION_WEST);
        assert!((west.x + 1.0).abs() < 1e-12);
        assert!((west.y - 0.0).abs() < 1e-12);

        // NE is 45 degrees clockwise from north.
        let ne = direction_vector(2);
        assert!((ne.x - std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-12);
        assert!((ne.y + std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-12);

        assert!((direction_angle_radians(8) - std::f64::consts::PI).abs() < 1e-12);
    }

    #[test]
    fn boxes_rotate_around_origin_and_pivot() {
        // 2x1 horizontal box from (0,0) to (2,1).
        let horizontal = Box2::from_xywh(0.0, 0.0, 2.0, 1.0);
        assert_eq!(horizontal.width(), 2.0);
        assert_eq!(horizontal.height(), 1.0);
        assert_eq!(horizontal.center(), Vec2::new(1.0, 0.5));

        // 90 degrees clockwise turns it into a 1x2 box spanning x[-1,0], y[0,2].
        let rotated = horizontal.rotated_quarter_turns(1);
        assert_eq!(rotated.min, Vec2::new(-1.0, 0.0));
        assert_eq!(rotated.max, Vec2::new(0.0, 2.0));
        assert_eq!(rotated.width(), 1.0);
        assert_eq!(rotated.height(), 2.0);

        // Four turns return to the original shape.
        let full = horizontal.rotated_quarter_turns(4);
        assert_eq!(full, horizontal);

        // Rotation around a pivot preserves the pivot-relative footprint.
        let pivot = Vec2::new(5.0, 5.0);
        let around = horizontal.rotated_around(pivot, 1);
        assert_eq!(
            around.center().distance(pivot),
            horizontal.center().distance(pivot)
        );
        assert_eq!(around, Box2::new(Vec2::new(9.0, 0.0), Vec2::new(10.0, 2.0)));

        let point = rotate_point(Vec2::new(1.0, 0.0), Vec2::ZERO, 1);
        assert_eq!(point, Vec2::new(0.0, 1.0));

        // Deserialization accepts flat and nested box forms.
        let flat: Box2 = serde_json::from_value(json!([-0.5, -0.5, 0.5, 0.5])).unwrap();
        assert_eq!(flat.min, Vec2::new(-0.5, -0.5));
        assert_eq!(flat.max, Vec2::new(0.5, 0.5));
        let nested: Box2 = serde_json::from_value(json!([[0, 0], [1, 2]])).unwrap();
        assert_eq!(nested.max, Vec2::new(1.0, 2.0));
        assert!(horizontal.overlaps(&Box2::from_xywh(1.5, 0.5, 1.0, 1.0)));
        assert!(!horizontal.overlaps(&Box2::from_xywh(2.0, 0.0, 1.0, 1.0)));
    }

    // -----------------------------------------------------------------
    // Catalog loading & validation
    // -----------------------------------------------------------------

    fn sample_catalog_json() -> serde_json::Value {
        json!({
            "metadata": {
                "factorio_version": "2.1.25",
                "base_only": true
            },
            "entities": {
                "beacon": {
                    "entity_type": "beacon",
                    "collision_box": [[-0.7, -0.7], [0.7, 0.7]],
                    "tile_width": 3,
                    "tile_height": 3,
                    "energy_usage_kw": 480.0,
                    "module_slots": 2,
                    "allowed_effects": ["speed", "productivity", "consumption"],
                    "supply_area_distance": 3,
                    "distribution_effectivity": 1.5,
                    "profile": [1.0, 0.7071067811865476, 0.5773502691896258]
                },
                "substation": {
                    "entity_type": "electric-pole",
                    "tile_width": 2,
                    "tile_height": 2,
                    "supply_area_distance": 18,
                    "maximum_wire_distance": 18
                },
                "roboport": {
                    "entity_type": "roboport",
                    "tile_width": 4,
                    "tile_height": 4,
                    "logistics_radius": 50,
                    "construction_radius": 110,
                    "charging_offsets": [[-0.5, -0.5], [0.5, -0.5], [-0.5, 0.5], [0.5, 0.5]],
                    "charging_energy_kw": 4000,
                    "energy_usage_kw": 1000,
                    "robot_slots_count": 7
                },
                "chemical-plant": {
                    "entity_type": "assembling-machine",
                    "collision_box": [-1.2, -1.2, 1.2, 1.2],
                    "tile_width": 3,
                    "tile_height": 3,
                    "crafting_speed": 1.25,
                    "energy_usage_kw": 210,
                    "drain_kw": 0,
                    "energy_source_type": "electric",
                    "module_slots": 3,
                    "fluid_boxes": [
                        {
                            "index": 1,
                            "volume": 1000,
                            "pipe_connections": [
                                {"position": [0.0, -1.5], "direction": 0, "flow_direction": "input-output"}
                            ]
                        },
                        {
                            "index": 2,
                            "volume": 1000,
                            "pipe_connections": {
                                "1": {"position": {"x": 1.5, "y": 0}, "direction": 4}
                            }
                        }
                    ]
                },
                "transport-belt": {
                    "entity_type": "transport-belt",
                    "collision_box": [0, 0, 1, 1],
                    "speed": 0.0625,
                    "items_per_sec": 30.0
                },
                "pipe-to-ground": {
                    "entity_type": "pipe-to-ground",
                    "max_distance": 10
                },
                "bulk-inserter": {
                    "entity_type": "inserter",
                    "inserter_speed": 14.4,
                    "base_stack_size": 4
                },
                "cargo-wagon": {
                    "entity_type": "cargo-wagon",
                    "inventory_size": 40
                },
                "locomotive": {
                    "entity_type": "locomotive",
                    "max_power_kw": 1000
                }
            },
            "modules": {
                "productivity-module-2": {
                    "category": "productivity",
                    "tier": 2,
                    "effects": {"productivity": 0.06, "consumption": 0.8, "speed": -0.15}
                },
                "speed-module-2": {
                    "category": "speed",
                    "tier": 2,
                    "speed": 0.3,
                    "consumption": 0.8
                },
                "efficiency-module-2": {
                    "category": "efficiency",
                    "tier": 2,
                    "effects": {"consumption": -0.5}
                }
            },
            "recipes": {
                "automation-science-pack": {
                    "category": "crafting",
                    "energy_required": 5.0,
                    "ingredients": [
                        {"type": "item", "name": "iron-plate", "amount": 1}
                    ],
                    "results": [
                        {"type": "item", "name": "automation-science-pack", "amount": 1}
                    ],
                    "allow_productivity": true
                },
                "iron-plate": {
                    "energy_required": 3.2,
                    "ingredients": [{"type": "item", "name": "iron-ore", "amount": 1}],
                    "results": [{"type": "item", "name": "iron-plate", "amount": 1}]
                }
            },
            "items": {
                "iron-plate": {"stack_size": 100},
                "automation-science-pack": 200,
                "crude-oil": 100
            },
            "research_bonuses": {
                "laboratory-speed": 6.0,
                "inserter-capacity-bonus": {
                    "total": 7.0,
                    "deltas": [1, 1, 1, 1, 1, 1, 1]
                }
            }
        })
    }

    fn sample_contract_json() -> serde_json::Value {
        json!({
            "schema_version": 1,
            "factorio_version": "2.1.25",
            "mods_policy": {"base_only": true},
            "inputs": {"train_1_2": ["iron-plate"]},
            "outputs": {
                "produced_science_packs": ["automation-science-pack"],
                "consumed_science_packs": ["automation-science-pack"]
            },
            "technology_constraints": {
                "allowed_modules": ["productivity-module-2", "speed-module-2", "efficiency-module-2"],
                "allowed_production_entities": ["chemical-plant", "beacon"],
                "allowed_power_entities": ["substation"],
                "allowed_transport_entities": [
                    "roboport", "transport-belt", "pipe-to-ground",
                    "bulk-inserter", "cargo-wagon", "locomotive"
                ],
                "research_bonuses": {
                    "laboratory-speed": 6,
                    "inserter-capacity-bonus": 7
                }
            }
        })
    }

    #[test]
    fn catalog_loads_flexible_schema_and_preserves_typed_fields() {
        let text = serde_json::to_string(&sample_catalog_json()).unwrap();
        let catalog = Catalog::from_json(&text).unwrap();
        catalog.validate().unwrap();

        let beacon = catalog.entity("beacon").unwrap();
        assert_eq!(beacon.entity_type, "beacon");
        assert_eq!(beacon.module_slots, Some(2));
        assert_eq!(beacon.distribution_effectivity, Some(1.5));
        assert_eq!(beacon.supply_area_distance, Some(3.0));
        assert_eq!(beacon.profile.len(), 3);
        assert!((beacon.profile[1] - std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-12);
        assert_eq!(beacon.allowed_effects.len(), 3);
        assert_eq!(beacon.footprint(), (3.0, 3.0));

        let plant = catalog.entity("chemical-plant").unwrap();
        assert_eq!(plant.fluid_boxes.len(), 2);
        assert_eq!(
            plant.fluid_boxes[0].pipe_connections[0].position,
            Vec2::new(0.0, -1.5)
        );
        assert_eq!(
            plant.fluid_boxes[0].pipe_connections[0].direction,
            DIRECTION_NORTH
        );
        assert_eq!(
            plant.fluid_boxes[1].pipe_connections[0].position,
            Vec2::new(1.5, 0.0)
        );
        assert_eq!(
            plant.fluid_boxes[1].pipe_connections[0].direction,
            DIRECTION_EAST
        );

        let roboport = catalog.entity("roboport").unwrap();
        assert_eq!(roboport.logistics_radius, Some(50.0));
        assert_eq!(roboport.construction_radius, Some(110.0));
        assert_eq!(roboport.charging_offsets.len(), 4);
        assert_eq!(roboport.charging_energy_kw, Some(4000.0));
        assert_eq!(roboport.robot_slots_count, Some(7));

        assert_eq!(
            catalog.entity("transport-belt").unwrap().items_per_sec,
            Some(30.0)
        );
        assert_eq!(
            catalog.entity("pipe-to-ground").unwrap().max_distance,
            Some(10.0)
        );
        assert_eq!(
            catalog.entity("bulk-inserter").unwrap().base_stack_size,
            Some(4)
        );
        assert_eq!(
            catalog.entity("cargo-wagon").unwrap().inventory_size,
            Some(40)
        );
        assert_eq!(
            catalog.entity("locomotive").unwrap().max_power_kw,
            Some(1000.0)
        );

        let prod2 = catalog.module("productivity-module-2").unwrap();
        assert_eq!(
            prod2.effects(),
            ModuleEffects {
                speed: -0.15,
                productivity: 0.06,
                consumption: 0.8,
                pollution: 0.0,
                quality: 0.0
            }
        );
        let speed2 = catalog.module("speed-module-2").unwrap();
        assert_eq!(speed2.effects.speed, 0.3);
        assert_eq!(speed2.effects.consumption, 0.8);

        let pack_recipe = catalog.recipe("automation-science-pack").unwrap();
        assert!(pack_recipe.allow_productivity);
        assert!(pack_recipe.produces("automation-science-pack"));
        assert_eq!(
            pack_recipe.ingredient_names().collect::<Vec<_>>(),
            vec!["iron-plate"]
        );
        assert!(!catalog.recipe("iron-plate").unwrap().allow_productivity);

        assert_eq!(catalog.stack_size("iron-plate"), Some(100));
        assert_eq!(catalog.stack_size("automation-science-pack"), Some(200));
        assert_eq!(catalog.research_bonus("laboratory-speed"), Some(6.0));
        assert_eq!(catalog.research_bonus("inserter-capacity-bonus"), Some(7.0));
        assert_eq!(
            catalog
                .research_bonuses
                .delta_sum("inserter-capacity-bonus"),
            Some(7.0)
        );
        assert_eq!(
            catalog
                .research_bonuses
                .deltas("inserter-capacity-bonus")
                .unwrap()
                .len(),
            7
        );
    }

    #[test]
    fn catalog_accepts_array_collections() {
        let json = json!({
            "metadata": {"factorio_version": "2.1.25", "base_only": true},
            "entities": [
                {"name": "beacon", "entity_type": "beacon"},
                {"name": "substation", "entity_type": "electric-pole"}
            ],
            "modules": [
                {"name": "speed-module-2", "speed": 0.3, "consumption": 0.8}
            ],
            "recipes": [
                {
                    "name": "automation-science-pack",
                    "ingredients": [{"name": "iron-plate", "amount": 1}],
                    "results": [{"name": "automation-science-pack", "amount": 1}]
                }
            ],
            "items": {"iron-plate": 100},
            "research_bonuses": {
                "totals": {"laboratory-speed": 6},
                "deltas": {"laboratory-speed": [0.2, 0.2]}
            }
        });
        let catalog: Catalog = serde_json::from_value(json).unwrap();
        assert_eq!(catalog.entities.len(), 2);
        assert_eq!(catalog.entity("beacon").unwrap().name, "beacon");
        assert_eq!(catalog.modules.len(), 1);
        assert_eq!(catalog.recipes.len(), 1);
        assert_eq!(catalog.research_bonus("laboratory-speed"), Some(6.0));
    }

    #[test]
    fn contract_validator_accepts_complete_catalog_and_reports_gaps() {
        let catalog: Catalog = serde_json::from_value(sample_catalog_json()).unwrap();
        let contract: BenchmarkContract = serde_json::from_value(sample_contract_json()).unwrap();
        catalog.validate_contract(&contract).unwrap();

        // Missing entity, module, science recipe, and bonus should all be
        // reported in one validation error instead of stopping at the first.
        let mut broken_json = sample_catalog_json();
        broken_json["entities"]
            .as_object_mut()
            .unwrap()
            .remove("roboport");
        broken_json["modules"]
            .as_object_mut()
            .unwrap()
            .remove("speed-module-2");
        broken_json["recipes"]
            .as_object_mut()
            .unwrap()
            .remove("automation-science-pack");
        broken_json["research_bonuses"]
            .as_object_mut()
            .unwrap()
            .insert("laboratory-speed".to_string(), json!(5.0));
        let broken: Catalog = serde_json::from_value(broken_json).unwrap();
        let err = broken.validate_contract(&contract).unwrap_err();
        let CatalogError::Validation(issues) = err else {
            panic!("expected validation error");
        };
        let joined = issues.join("\n");
        assert!(joined.contains("roboport"));
        assert!(joined.contains("speed-module-2"));
        assert!(joined.contains("automation-science-pack"));
        assert!(joined.contains("laboratory-speed"));
    }

    #[test]
    fn structural_validation_catches_bad_values() {
        let bad = json!({
            "metadata": {"factorio_version": "2.1.25", "base_only": true},
            "entities": {
                "bad": {
                    "name": "bad",
                    "fluid_boxes": [
                        {"pipe_connections": [{"position": {"x": 0, "y": 0}, "direction": 4}]}
                    ],
                    "profile": [-1.0]
                }
            },
            "recipes": {},
            "items": {"zero": {"stack_size": 0}}
        });
        let catalog: Catalog = serde_json::from_value(bad).unwrap();
        let issues = catalog.structural_issues();
        assert!(issues.iter().any(|issue| issue.contains("profile")));
        assert!(issues.iter().any(|issue| issue.contains("stack_size 0")));
    }

    #[test]
    fn workspace_catalog_matches_contract_when_present() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let catalog_path = root.join("data/catalog.json");
        let contract_path = root.join("spec/benchmark_contract.json");
        if catalog_path.exists() {
            let catalog = Catalog::load(&catalog_path).unwrap();
            catalog.validate().unwrap();
            if contract_path.exists() {
                let contract = BenchmarkContract::load(&contract_path).unwrap();
                catalog.validate_contract(&contract).unwrap();
            }
            assert!(!catalog.entities.is_empty());
            assert!(!catalog.recipes.is_empty());
        }
    }

    // -----------------------------------------------------------------
    // Blueprint codec: complex round trips
    // -----------------------------------------------------------------

    fn complex_blueprint() -> Blueprint {
        let mut blueprint = Blueprint::with_label("Complex 2.0 Stamp")
            .description("Modules, logistics, circuits, schedules and wires")
            .version(FACTORIO_2_1_25_VERSION)
            .snapshot_to_grid(1.0, 1.0)
            .absolute_snapping(true)
            .add_icon(SignalId::item("assembling-machine-3"))
            .add_icon(SignalId::virtual_signal("signal-production"));
        blueprint.label_color = Some(Color {
            r: 0.1,
            g: 0.2,
            b: 0.3,
            a: 1.0,
            extra: Default::default(),
        });
        blueprint.position_relative_to_grid = Some(Position::new(0.5, 0.5));

        let assembler = BlueprintEntity::at("assembling-machine-3", 0.5, 0.5)
            .with_number(1)
            .with_direction(4)
            .with_quality("normal")
            .with_recipe("automation-science-pack")
            .with_bar(10)
            .with_items(vec![InsertPlan::new("productivity-module-2")
                .with_inventory(1, 0, 2)
                .with_inventory(1, 1, 2)])
            .with_control_behavior(json!({
                "circuit_enabled": true,
                "circuit_condition": {"first_signal": {"type": "item", "name": "iron-plate"}, "comparator": ">", "constant": 5}
            }));
        blueprint.push_entity(assembler);

        let beacon = BlueprintEntity::at("beacon", 3.0, 0.5)
            .with_number(2)
            .with_direction(0)
            .with_items(vec![InsertPlan::new("speed-module-2")
                .with_inventory(1, 0, 1)
                .with_inventory(1, 1, 1)]);
        blueprint.push_entity(beacon);

        let underground = BlueprintEntity::at("underground-belt", 5.0, 0.5)
            .with_number(3)
            .with_direction(4)
            .with_quality("uncommon");
        let mut underground = underground;
        underground.entity_type = Some("input".to_string());
        blueprint.push_entity(underground);

        let splitter = BlueprintEntity::at("express-splitter", 7.0, 0.5)
            .with_number(4)
            .with_direction(2);
        let mut splitter = splitter;
        splitter.priority = Some("left".to_string());
        splitter.input_priority = Some("left".to_string());
        splitter.output_priority = Some("right".to_string());
        splitter.filter = Some(ItemId::new("iron-plate").with_quality("normal"));
        blueprint.push_entity(splitter);

        let chest = BlueprintEntity::at("buffer-chest", 9.0, 0.5)
            .with_number(5)
            .with_direction(0)
            .with_request_filters(RequestFilters {
                sections: vec![LogisticSection {
                    index: 1,
                    filters: vec![LogisticFilter {
                        index: Some(0),
                        name: Some("iron-plate".to_string()),
                        quality: Some("normal".to_string()),
                        comparator: Some("=".to_string()),
                        count: Some(200),
                        signal: None,
                        extra: Default::default(),
                    }],
                    group: Some("inputs".to_string()),
                    active: Some(true),
                    extra: Default::default(),
                }],
                extra: Default::default(),
            });
        blueprint.push_entity(chest);

        let station = BlueprintEntity::at("train-stop", 11.0, 0.5).with_number(6);
        let mut station = station;
        station.station = Some("Iron Drop".to_string());
        station.bar = Some(5);
        station.filters = Some(vec![EntityFilter {
            name: Some("iron-plate".to_string()),
            ..Default::default()
        }]);
        station.color = Some(Color {
            r: 1.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
            extra: Default::default(),
        });
        blueprint.push_entity(station);

        blueprint.wires.push([1, 1, 2, 1]);
        blueprint.wires.push([1, 2, 6, 1]);
        blueprint.add_tile("concrete", Position::new(0.0, 0.0));
        blueprint.add_tile("refined-concrete", Position::new(1.0, 0.0));

        let mut schedule = TrainSchedule {
            orientation: Some(1.5),
            position: Some(Position::new(11.0, 1.0)),
            ..Default::default()
        };
        schedule.records.push(ScheduleRecord {
            station: Some("Iron Drop".to_string()),
            wait_conditions: vec![
                WaitCondition {
                    condition_type: "time".to_string(),
                    compare: Some(">=".to_string()),
                    ticks: Some(60),
                    ..Default::default()
                },
                WaitCondition {
                    condition_type: "full_cargo".to_string(),
                    ..Default::default()
                },
            ],
            extra: Default::default(),
        });
        schedule.locomotives.push(ScheduleLocomotive {
            entity_number: 6,
            position: Position::new(11.0, 0.5),
            extra: Default::default(),
        });
        blueprint.schedules.push(BlueprintSchedule {
            schedule,
            extra: Default::default(),
        });

        blueprint
    }

    #[test]
    fn complex_blueprint_round_trips_through_wire_format() {
        let blueprint = complex_blueprint();
        let encoded = blueprint.encode();
        assert!(encoded.starts_with('0'));
        assert!(!encoded.contains('\n'));

        let decoded = Blueprint::decode(&encoded).unwrap();
        assert_eq!(decoded, blueprint);
        assert_eq!(
            BlueprintOrBook::decode(&encoded).unwrap(),
            BlueprintOrBook::Blueprint(blueprint.clone())
        );
        assert_eq!(
            encoded,
            decode_blueprint(&encode_blueprint(&decoded))
                .unwrap()
                .encode()
        );

        // Verify the compressed JSON actually has the Factorio 2.0 shape.
        let json = unpack_payload(&encoded);
        assert_eq!(json["blueprint"]["label"], "Complex 2.0 Stamp");
        assert_eq!(json["blueprint"]["version"], FACTORIO_2_1_25_VERSION);
        assert_eq!(
            json["blueprint"]["snap-to-grid"],
            json!({"x": 1.0, "y": 1.0})
        );
        assert_eq!(json["blueprint"]["absolute-snapping"], true);
        assert_eq!(
            json["blueprint"]["position-relative-to-grid"],
            json!({"x": 0.5, "y": 0.5})
        );
        assert!(json["blueprint"].get("snap_to_grid").is_none());
        assert!(json["blueprint"].get("absolute_snapping").is_none());
        assert!(json["blueprint"].get("position_relative_to_grid").is_none());
        assert_eq!(json["blueprint"]["entities"][0]["entity_number"], 1);
        assert_eq!(json["blueprint"]["entities"][0]["direction"], 4);
        assert_eq!(
            json["blueprint"]["entities"][0]["items"][0]["id"]["name"],
            "productivity-module-2"
        );
        assert_eq!(
            json["blueprint"]["entities"][0]["items"][0]["items"]["in_inventory"][0]["count"],
            2
        );
        assert_eq!(json["blueprint"]["entities"][2]["type"], "input");
        assert_eq!(json["blueprint"]["entities"][3]["priority"], "left");
        assert_eq!(
            json["blueprint"]["entities"][3]["filter"]["name"],
            "iron-plate"
        );
        assert_eq!(
            json["blueprint"]["entities"][4]["request_filters"]["sections"][0]["filters"][0]
                ["count"],
            200
        );
        assert_eq!(json["blueprint"]["entities"][5]["station"], "Iron Drop");
        assert_eq!(json["blueprint"]["wires"][1], json!([1, 2, 6, 1]));
        assert_eq!(
            json["blueprint"]["schedules"][0]["schedule"]["records"][0]["station"],
            "Iron Drop"
        );
    }

    #[test]
    fn unknown_blueprint_fields_are_preserved() {
        let source = complex_blueprint();
        let mut blueprint = source.clone();
        blueprint
            .extra
            .insert("custom_root_field".to_string(), json!({"keep": true}));
        blueprint.entities[0]
            .extra
            .insert("custom_entity_field".to_string(), json!([1, 2, 3]));
        let decoded = Blueprint::decode(&blueprint.encode()).unwrap();
        assert_eq!(
            decoded.extra.get("custom_root_field"),
            Some(&json!({"keep": true}))
        );
        assert_eq!(
            decoded.entities[0].extra.get("custom_entity_field"),
            Some(&json!([1, 2, 3]))
        );
    }

    #[test]
    fn blueprint_book_round_trips_with_active_index_and_icons() {
        let book = BlueprintBook::builder()
            .label("Nauvis Science")
            .description("Stamp collection")
            .version(FACTORIO_2_1_25_VERSION)
            .active_index(1)
            .icon(SignalId::item("automation-science-pack"))
            .add_labeled_blueprint("Smelting", Blueprint::with_label("Smelting"))
            .add_blueprint(complex_blueprint().label("Science"))
            .build();

        assert_eq!(book.blueprints.len(), 2);
        assert_eq!(book.blueprints[0].index, 0);
        assert_eq!(book.blueprints[1].index, 1);
        assert_eq!(book.active_index, 1);

        let encoded = book.encode();
        let decoded = BlueprintBook::decode(&encoded).unwrap();
        assert_eq!(decoded, book);
        assert_eq!(
            BlueprintOrBook::decode(&encoded).unwrap(),
            BlueprintOrBook::BlueprintBook(book.clone())
        );
        let json = unpack_payload(&encoded);
        assert_eq!(json["blueprint_book"]["active_index"], 1);
        assert_eq!(json["blueprint_book"]["blueprints"][1]["index"], 1);
        assert_eq!(
            json["blueprint_book"]["blueprints"][1]["blueprint"]["label"],
            "Science"
        );

        assert!(Blueprint::decode(&encoded).is_err());
        assert!(BlueprintBook::decode(&complex_blueprint().encode()).is_err());
    }

    // -----------------------------------------------------------------
    // Blueprint builders, translate, rotate and stamp
    // -----------------------------------------------------------------

    #[test]
    fn builder_stamps_blueprints_with_remapped_entities_and_wires() {
        let mut builder = BlueprintBuilder::new();
        builder.label("Base").snap_to_grid(2.0, 2.0);
        let assembler = builder.add_entity_at("assembling-machine-3", 1.0, 1.0);
        let beacon = builder.add_entity_at("beacon", 3.0, 1.0);
        builder.add_wire([assembler, 1, beacon, 1]);
        builder.add_tile("concrete", Position::new(1.0, 1.0));
        let template = builder.build();

        let mut target = Blueprint::with_label("Stamped");
        target
            .merge_stamped(&template, Position::new(10.0, 0.0))
            .unwrap();
        target
            .merge_stamped(&template, Position::new(10.0, 10.0))
            .unwrap();

        assert_eq!(target.entities.len(), 4);
        assert_eq!(target.entities[0].entity_number, 1);
        assert_eq!(target.entities[1].entity_number, 2);
        assert_eq!(target.entities[2].entity_number, 3);
        assert_eq!(target.entities[3].entity_number, 4);
        assert_eq!(target.entities[2].position, Position::new(11.0, 11.0));
        assert_eq!(target.entities[3].position, Position::new(13.0, 11.0));
        assert_eq!(target.wires, vec![[1, 1, 2, 1], [3, 1, 4, 1]]);
        assert_eq!(target.tiles.len(), 2);
        assert_eq!(target.tiles[1].position, Position::new(11.0, 11.0));
        target.validate().unwrap();
    }

    #[test]
    fn blueprint_translate_and_rotate_updates_geometry() {
        let mut blueprint = Blueprint::with_label("Rotate");
        blueprint.push_entity(
            BlueprintEntity::at("assembling-machine-3", 2.0, 0.0).with_direction(DIRECTION_NORTH),
        );
        blueprint
            .push_entity(BlueprintEntity::at("beacon", 0.0, 1.0).with_direction(DIRECTION_EAST));
        blueprint.add_tile("concrete", Position::new(0.0, 0.0));
        blueprint.wires.push([1, 1, 2, 1]);

        let translated = blueprint.translated(Position::new(5.0, 7.0));
        assert_eq!(translated.entities[0].position, Position::new(7.0, 7.0));
        assert_eq!(translated.entities[1].position, Position::new(5.0, 8.0));
        assert_eq!(translated.tiles[0].position, Position::new(5.0, 7.0));

        blueprint.rotate_quarter_turns(1);
        // (2,0) clockwise 90 degrees around origin -> (0,2)
        assert_eq!(blueprint.entities[0].position, Position::new(0.0, 2.0));
        assert_eq!(blueprint.entities[0].direction, Some(DIRECTION_EAST));
        // (0,1) -> (-1,0)
        assert_eq!(blueprint.entities[1].position, Position::new(-1.0, 0.0));
        assert_eq!(blueprint.entities[1].direction, Some(DIRECTION_SOUTH));
        assert_eq!(blueprint.tiles[0].position, Position::new(0.0, 0.0));

        // Rotating twice more around pivot keeps directions 16-way valid.
        blueprint.rotate_quarter_turns_around(Position::new(1.0, 1.0), 3);
        blueprint.validate().unwrap();
        for entity in &blueprint.entities {
            assert!(is_valid_direction(entity.direction.unwrap()));
        }
        assert_eq!(blueprint.wires, vec![[1, 1, 2, 1]]);
    }

    #[test]
    fn stamp_does_not_mutate_source_template() {
        let template = complex_blueprint();
        let copy = template.clone();
        let mut target = Blueprint::new();
        target
            .merge_stamped(&template, Position::new(100.0, 50.0))
            .unwrap();
        assert_eq!(template, copy);
        assert_eq!(target.entities[0].position, Position::new(100.5, 50.5));
        assert_eq!(
            target.schedules[0].schedule.locomotives[0].position,
            Position::new(111.0, 50.5)
        );
    }

    #[test]
    fn blueprint_book_builder_handles_existing_indices() {
        let mut book = BlueprintBook::with_label("Book");
        let first = book.add_blueprint(Blueprint::with_label("A"));
        let second = book.add_blueprint(Blueprint::with_label("B"));
        assert_eq!((first, second), (0, 1));
        let third = book.push_blueprint(Blueprint::with_label("C"));
        assert_eq!(third, 2);
        let decoded = BlueprintBook::decode(&book.encode()).unwrap();
        assert_eq!(decoded, book);
    }

    // -----------------------------------------------------------------
    // Error handling
    // -----------------------------------------------------------------

    #[test]
    fn malformed_blueprint_strings_return_clear_errors() {
        assert!(matches!(
            BlueprintOrBook::decode(""),
            Err(BlueprintError::Empty)
        ));
        assert!(matches!(
            BlueprintOrBook::decode("   "),
            Err(BlueprintError::Empty)
        ));
        assert!(matches!(
            BlueprintOrBook::decode("1eJx"),
            Err(BlueprintError::UnsupportedVersion('1'))
        ));
        assert!(matches!(
            BlueprintOrBook::decode("0!!!!"),
            Err(BlueprintError::Base64(_))
        ));
        assert!(matches!(
            BlueprintOrBook::decode("0"),
            Err(BlueprintError::Encoding(_))
        ));

        // Not valid zlib.
        let garbage = format!("0{}", STANDARD.encode(b"not zlib"));
        assert!(matches!(
            BlueprintOrBook::decode(&garbage),
            Err(BlueprintError::Zlib(_))
        ));

        // Valid zlib but not JSON.
        let not_json = pack_payload("this is not json");
        assert!(matches!(
            BlueprintOrBook::decode(&not_json),
            Err(BlueprintError::Json(_))
        ));

        // Valid JSON but missing blueprint root.
        let missing_root = pack_payload("{}");
        assert!(matches!(
            BlueprintOrBook::decode(&missing_root),
            Err(BlueprintError::UnsupportedRoot)
        ));
        let array_root = pack_payload("[1, 2, 3]");
        assert!(matches!(
            BlueprintOrBook::decode(&array_root),
            Err(BlueprintError::UnsupportedRoot)
        ));
        let both_roots = pack_payload(r#"{"blueprint":{},"blueprint_book":{}}"#);
        assert!(matches!(
            BlueprintOrBook::decode(&both_roots),
            Err(BlueprintError::UnsupportedRoot)
        ));
    }

    #[test]
    fn malformed_blueprint_contents_fail_validation() {
        let invalid_direction = pack_payload(
            &json!({
                "blueprint": {
                    "item": "blueprint",
                    "version": FACTORIO_2_1_25_VERSION,
                    "entities": [
                        {
                            "entity_number": 1,
                            "name": "transport-belt",
                            "position": {"x": 0.0, "y": 0.0},
                            "direction": 16
                        }
                    ]
                }
            })
            .to_string(),
        );
        let err = decode_blueprint(&invalid_direction).unwrap_err();
        assert!(matches!(err, BlueprintError::Validation(_)));
        assert!(err.to_string().contains("invalid direction 16"));

        let duplicate_numbers = pack_payload(
            &json!({
                "blueprint": {
                    "entities": [
                        {"entity_number": 1, "name": "pipe", "position": {"x": 0.0, "y": 0.0}},
                        {"entity_number": 1, "name": "pipe", "position": {"x": 1.0, "y": 0.0}}
                    ]
                }
            })
            .to_string(),
        );
        let err = decode_blueprint(&duplicate_numbers).unwrap_err();
        assert!(matches!(err, BlueprintError::Validation(_)));
        assert!(err.to_string().contains("duplicate entity_number 1"));

        let dangling_wire = pack_payload(
            &json!({
                "blueprint": {
                    "entities": [
                        {"entity_number": 1, "name": "pipe", "position": {"x": 0.0, "y": 0.0}}
                    ],
                    "wires": [[1, 1, 99, 1]]
                }
            })
            .to_string(),
        );
        let err = decode_blueprint(&dangling_wire).unwrap_err();
        assert!(matches!(err, BlueprintError::Validation(_)));
        assert!(err.to_string().contains("missing entity"));
    }

    #[test]
    fn blueprint_string_accepts_unpadded_base64() {
        let blueprint = Blueprint::with_label("Padding").add_icon(SignalId::item("pipe"));
        let encoded = blueprint.encode();
        let unpadded = format!("0{}", encoded[1..].trim_end_matches('='));
        let decoded = Blueprint::decode(&unpadded).unwrap();
        assert_eq!(decoded, blueprint);
    }

    #[test]
    fn version_packing_matches_factorio_layout() {
        assert_eq!(FACTORIO_2_1_25_VERSION, pack_factorio_version(2, 1, 25));
        assert_eq!(FACTORIO_2_0_0_VERSION, pack_factorio_version(2, 0, 0));
        assert!(FACTORIO_2_1_25_VERSION > FACTORIO_2_0_0_VERSION);
        assert_eq!(0x0002_0001_0019_0000u64, FACTORIO_2_1_25_VERSION);
    }

    #[test]
    fn snap_fields_serialize_kebab_case_and_accept_snake_case_aliases() {
        let legacy_snake = pack_payload(
            &json!({
                "blueprint": {
                    "item": "blueprint",
                    "version": FACTORIO_2_1_25_VERSION,
                    "snap_to_grid": {"x": 60.0, "y": 48.0},
                    "absolute_snapping": true,
                    "position_relative_to_grid": {"x": 2.0, "y": 4.0},
                    "entities": [
                        {"entity_number": 1, "name": "pipe", "position": {"x": 5.5, "y": 6.5}}
                    ]
                }
            })
            .to_string(),
        );
        let decoded = Blueprint::decode(&legacy_snake).expect("legacy snake_case should decode");
        assert_eq!(decoded.snap_to_grid, Some(Position::new(60.0, 48.0)));
        assert_eq!(decoded.absolute_snapping, Some(true));
        assert_eq!(
            decoded.position_relative_to_grid,
            Some(Position::new(2.0, 4.0))
        );

        // Re-encoding must emit canonical Factorio kebab-case keys.
        let reencoded = decoded.encode();
        let json = unpack_payload(&reencoded);
        assert_eq!(json["blueprint"]["snap-to-grid"], json!({"x": 60.0, "y": 48.0}));
        assert_eq!(json["blueprint"]["absolute-snapping"], true);
        assert_eq!(
            json["blueprint"]["position-relative-to-grid"],
            json!({"x": 2.0, "y": 4.0})
        );
        assert!(json["blueprint"].get("snap_to_grid").is_none());
        assert!(json["blueprint"].get("absolute_snapping").is_none());
        assert!(json["blueprint"].get("position_relative_to_grid").is_none());
    }
}
