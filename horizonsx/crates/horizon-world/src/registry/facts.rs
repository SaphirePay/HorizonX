//! The part of `facts.json` the block registry reads, deserialized as it
//! streams: each row's state (its fifth column) and the defaults.
use crate::chunk::BlockState;
use serde::{
    Deserialize, Deserializer,
    de::{self, IgnoredAny, SeqAccess, Visitor},
};
use std::{collections::BTreeMap, fmt};

#[derive(Deserialize)]
pub(super) struct Facts {
    #[serde(deserialize_with = "state_rows")]
    pub states: Vec<Row>,
    pub defaults: BTreeMap<String, i64>,
}

/// Intern as rows arrive. Dropping duplicate maps immediately also
/// reduces peak memory while parsing large registries.
fn state_rows<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Row>, D::Error> {
    struct Rows;
    impl<'de> Visitor<'de> for Rows {
        type Value = Vec<Row>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("registry states")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<Row>, A::Error> {
            let mut unique = std::collections::HashSet::<crate::chunk::BlockProperties>::new();
            let mut rows = Vec::new();
            while let Some(mut row) = seq.next_element::<Row>()? {
                let props = &mut row.state.properties;
                if let Some(known) = unique.get(props) {
                    *props = known.clone();
                } else {
                    unique.insert(props.clone());
                }
                rows.push(row);
            }
            Ok(rows)
        }
    }
    d.deserialize_seq(Rows)
}

/// One `states` row: `[name, air, fluid, description, state, ...]`, keeping
/// the two flags and the state.
pub(super) struct Row {
    pub air: bool,
    pub fluid: bool,
    pub state: BlockState,
}

impl<'de> Deserialize<'de> for Row {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RowVisitor;
        impl<'de> Visitor<'de> for RowVisitor {
            type Value = Row;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a registry state row")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Row, A::Error> {
                let length = |i| de::Error::invalid_length(i, &self);
                seq.next_element::<IgnoredAny>()?.ok_or_else(|| length(0))?;
                let air = seq.next_element::<bool>()?.ok_or_else(|| length(1))?;
                let fluid = seq.next_element::<bool>()?.ok_or_else(|| length(2))?;
                seq.next_element::<IgnoredAny>()?.ok_or_else(|| length(3))?;
                let state = seq.next_element::<State>()?.ok_or_else(|| length(4))?;
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Row {
                    air,
                    fluid,
                    state: state.0,
                })
            }
        }
        deserializer.deserialize_seq(RowVisitor)
    }
}

/// A state as BlockState::from_nbt reads it: a name, or `{"id", "properties"}`.
struct State(BlockState);

impl<'de> Deserialize<'de> for State {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Dispatch the two shapes directly. An untagged enum first
        // buffered every property in an intermediate tree.
        struct StateVisitor;
        impl<'de> Visitor<'de> for StateVisitor {
            type Value = State;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a block name or state object")
            }

            fn visit_str<E: de::Error>(self, name: &str) -> Result<State, E> {
                self.visit_string(name.to_owned())
            }

            fn visit_string<E: de::Error>(self, name: String) -> Result<State, E> {
                Ok(State(BlockState {
                    name,
                    properties: Default::default(),
                }))
            }

            fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<State, A::Error> {
                #[derive(Deserialize)]
                struct Full {
                    id: String,
                    #[serde(default)]
                    properties: BTreeMap<String, String>,
                }
                let full = Full::deserialize(de::value::MapAccessDeserializer::new(map))?;
                Ok(State(BlockState {
                    name: full.id,
                    properties: full.properties.into(),
                }))
            }
        }
        deserializer.deserialize_any(StateVisitor)
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        DATA_VERSION,
        chunk::BlockState,
        nbt::Tag,
        registry::{BlockRegistry, BlockStateId},
    };
    use serde_json::Value;
    use std::path::Path;

    #[test]
    fn reads_states_and_defaults() {
        let json = br#"{"defaults": {"minecraft:air": 0, "minecraft:oak_slab": 2},
            "states": [
              ["minecraft:air", true, false, "Block{minecraft:air}", "minecraft:air"],
              ["minecraft:oak_slab", false, false, "x", {"id": "minecraft:oak_slab", "properties": {"type": "top"}}, "extra"],
              ["minecraft:oak_slab", false, true, "x", {"id": "minecraft:oak_slab", "properties": {"type": "bottom"}}]
            ], "other": [1, 2]}"#;
        let (registry, flags) = BlockRegistry::from_facts_json_with_flags(&json[..]).unwrap();
        assert_eq!(registry.len(), 3);
        assert_eq!(flags, [(true, false), (false, false), (false, true)]);
        assert_eq!(
            registry.default_state("minecraft:oak_slab"),
            Some(BlockStateId(2))
        );
        let top = BlockState {
            name: "minecraft:oak_slab".into(),
            properties: [("type".into(), "top".into())].into(),
        };
        assert_eq!(registry.id(&top), Some(BlockStateId(1)));
        // A default naming another block, a short row, a missing default.
        for bad in [
            &br#"{"defaults": {"minecraft:air": 1}, "states": [["minecraft:air", true, false, "", "minecraft:air"], ["minecraft:stone", false, false, "", "minecraft:stone"]]}"#[..],
            br#"{"defaults": {"minecraft:air": 0}, "states": [["minecraft:air", true, false, ""]]}"#,
            br#"{"defaults": {}, "states": [["minecraft:air", true, false, "", "minecraft:air"]]}"#,
        ] {
            assert!(BlockRegistry::from_facts_json(bad).is_err());
        }
    }

    #[test]
    fn rejects_duplicate_and_malformed_states() {
        for state in [
            r#"{"id":"test:stone","properties":null}"#,
            r#"{"id":"test:stone","properties":{"age":2}}"#,
            r#"{"id":"test:stone","id":"test:stone"}"#,
            r#"{"properties":{}}"#,
            "true",
            "null",
        ] {
            assert!(serde_json::from_str::<super::State>(state).is_err());
        }
        let duplicated = br#"{"defaults":{"test:stone":0},"states":[
            ["test:stone",false,false,"","test:stone"],
            ["test:stone",false,false,"",{"id":"test:stone"}]
        ]}"#;
        assert!(BlockRegistry::from_facts_json(&duplicated[..]).is_err());
    }

    /// The streamed registry is the one the JSON and NBT trees built.
    #[test]
    fn matches_the_tree_built_registry() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../.local/horizon-client/26.3/facts.json");
        let Ok(bytes) = std::fs::read(&path) else {
            eprintln!("skipped: no prepared facts.json");
            return;
        };
        fn tag(v: &Value) -> Tag {
            match v {
                Value::String(s) => Tag::String(s.as_str().into()),
                Value::Number(n) => Tag::Int(n.as_i64().unwrap() as i32),
                Value::Object(o) => {
                    Tag::Compound(o.iter().map(|(k, v)| (k.as_str().into(), tag(v))).collect())
                }
                _ => unreachable!(),
            }
        }
        let facts: Value = serde_json::from_slice(&bytes).unwrap();
        let rows = facts["states"].as_array().unwrap();
        let tree = BlockRegistry::from_nbt(&Tag::compound([
            ("DataVersion", Tag::Int(DATA_VERSION)),
            (
                "states",
                Tag::List(rows.iter().map(|r| tag(&r[4])).collect()),
            ),
            ("defaults", tag(&facts["defaults"])),
        ]))
        .unwrap();
        let (streamed, flags) = BlockRegistry::from_facts_json_with_flags(&bytes[..]).unwrap();
        let (file, file_flags) =
            BlockRegistry::from_facts_file_with_flags(std::fs::File::open(&path).unwrap()).unwrap();
        assert_eq!(streamed.len(), tree.len());
        assert_eq!(file.len(), tree.len());
        assert_eq!(file_flags, flags);
        for (i, row) in rows.iter().enumerate() {
            let id = BlockStateId(i as u32);
            assert_eq!(streamed.state(id), tree.state(id));
            assert_eq!(file.state(id), tree.state(id));
            assert_eq!(file.id(tree.state(id).unwrap()), Some(id));
            assert_eq!(
                flags[i],
                (row[1].as_bool().unwrap(), row[2].as_bool().unwrap())
            );
        }
        for name in facts["defaults"].as_object().unwrap().keys() {
            assert_eq!(streamed.default_state(name), tree.default_state(name));
            assert_eq!(file.default_state(name), tree.default_state(name));
        }
    }
}
