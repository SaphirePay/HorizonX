//! Isolate the mob loader's process-wide archetype registry from other tests.
use horizon_client::mobs::MobTypes;
use std::fs;

#[test]
fn dedicated_mob_types_keep_gameplay_data_and_model_presence() {
    let dir = std::env::temp_dir().join(format!("horizon-mob-models-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("entity-types.json"),
        r#"{"minecraft:zombie":{"width":0.63,"height":1.95,
            "attributes":{"minecraft:max_health":34.0,"minecraft:movement_speed":0.123}},
            "minecraft:skeleton":{"width":0.6}}"#,
    )
    .unwrap();
    fs::write(
        dir.join("entity-models.json"),
        r#"{"minecraft:zombie#main":{"children":{"head":{"pose":[1,2,3]}}}}"#,
    )
    .unwrap();
    let client = MobTypes::load(&dir).unwrap();
    let server = MobTypes::for_server(&dir).unwrap();
    assert_eq!(client.types.len(), 1);
    assert_eq!(server.types.len(), 1);
    let a = &client.types["minecraft:zombie"];
    let b = &server.types["minecraft:zombie"];
    assert_eq!(
        (a.width, a.height, a.max_health),
        (b.width, b.height, b.max_health)
    );
    assert_eq!(a.attributes, b.attributes);
    assert_eq!(a.speed, b.speed);
    assert!(!a.model.children.is_empty());
    assert!(b.model.children.is_empty() && b.layers.is_empty());
    fs::remove_file(dir.join("entity-models.json")).unwrap();
    fs::remove_file(dir.join("entity-types.json")).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[test]
fn dedicated_and_client_types_match_prepared_resources() {
    let Some(path) = std::env::var_os("HORIZON_TEST_RESOURCES") else {
        return;
    };
    let root = std::path::PathBuf::from(path);
    let client = MobTypes::load(&root).unwrap();
    let server = MobTypes::for_server(&root).unwrap();
    assert!(!client.types.is_empty());
    assert_eq!(client.types.len(), server.types.len());
    for (id, a) in &client.types {
        let b = &server.types[id];
        assert_eq!(a.species, b.species);
        assert_eq!(
            (a.width, a.height, a.eye_height),
            (b.width, b.height, b.eye_height)
        );
        assert_eq!(a.attributes, b.attributes);
        assert_eq!(a.food, b.food);
        assert_eq!(a.tempt, b.tempt);
        assert!(b.layers.is_empty() && b.model.children.is_empty());
    }
}
