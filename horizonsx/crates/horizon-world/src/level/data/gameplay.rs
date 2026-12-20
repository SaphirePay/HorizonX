//! Typed projection of gameplay facts. Scalar conversions deliberately retain Value's
//! permissive defaults; maps retain its last-key-wins behavior. Repeated geometry stays
//! borrowed until it is interned, rather than allocating a JSON tree for every state.
use super::GameplayStateSource;
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, SeqAccess, Visitor},
};
use serde_json::{Value, value::RawValue};
use std::{
    fmt, fs, io,
    marker::PhantomData,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::SystemTime,
};

struct Source {
    path: PathBuf,
    modified: SystemTime,
    len: u64,
    bytes: Weak<Vec<u8>>,
}

/// Block facts and world generation can read the same large export
/// concurrently at startup. Share the input only during overlapping loads.
/// The final reader releases its bytes even if no other world ever opens.
pub fn read(root: &Path) -> io::Result<Arc<Vec<u8>>> {
    static LOADING: Mutex<Option<Source>> = Mutex::new(None);
    read_from(root, &LOADING)
}

fn read_from(root: &Path, active: &Mutex<Option<Source>>) -> io::Result<Arc<Vec<u8>>> {
    let path = std::path::absolute(root.join("gameplay-facts.json"))?;
    let metadata = fs::metadata(&path)?;
    let Ok(modified) = metadata.modified() else {
        return fs::read(path).map(Arc::new);
    };
    let len = metadata.len();
    let mut loading = active.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(source) = &*loading
        && source.path == path
        && source.modified == modified
        && source.len == len
        && let Some(bytes) = source.bytes.upgrade()
    {
        return Ok(bytes);
    }
    let bytes = Arc::new(fs::read(&path)?);
    *loading = Some(Source {
        path,
        modified,
        len,
        bytes: Arc::downgrade(&bytes),
    });
    Ok(bytes)
}

#[test]
fn overlapping_readers_release_the_export_and_observe_replacements() {
    let root = std::env::temp_dir().join(format!("horizon-facts-overlap-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let path = root.join("gameplay-facts.json");
    fs::write(&path, b"{}").unwrap();
    let cache = Mutex::new(None);
    let first = read_from(&root, &cache).unwrap();
    let reader = read_from(&root, &cache).unwrap();
    assert!(Arc::ptr_eq(&first, &reader));
    let old = Arc::downgrade(&first);
    fs::write(&path, br#"{"states":[]}"#).unwrap();
    assert_eq!(read_from(&root, &cache).unwrap().as_slice(), br#"{"states":[]}"#);
    assert_eq!(first.as_slice(), b"{}");
    drop((reader, first));
    assert!(old.upgrade().is_none());
    fs::remove_file(path).unwrap();
    fs::remove_dir(root).unwrap();
}

/// Decode the scalar fields used by both level behaviours and client block facts.
/// Shapes stay borrowed from the input. The separate non-allocating pass checks
/// ranges and depth even inside raw shapes and overwritten values, and reports
/// the same JSON errors as the original full-document reader.
pub fn decode(bytes: &[u8]) -> serde_json::Result<Option<Vec<Entry<'_>>>> {
    std::thread::scope(|scope| {
        let valid = scope.spawn(|| serde_json::from_slice::<Validate>(bytes));
        let raw = serde_json::from_slice::<Gameplay<'_>>(bytes);
        valid
            .join()
            .unwrap_or_else(|e| std::panic::resume_unwind(e))?;
        Ok(raw?.states.0)
    })
}

// RawValue skips numeric range and depth checks. A non-allocating validation pass
// keeps the original Value loader's JSON errors, even in overwritten/unused fields.
#[derive(Default)]
pub(super) struct Validate;
impl<'de> Container<'de> for Validate {}
impl<'de> Deserialize<'de> for Validate {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        container(d)
    }
}

trait Container<'de>: Default {
    fn map<A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        while map.next_key::<serde::de::IgnoredAny>()?.is_some() {
            map.next_value::<Validate>()?;
        }
        Ok(Self::default())
    }
    fn seq<A: SeqAccess<'de>>(mut seq: A) -> Result<Self, A::Error> {
        while seq.next_element::<Validate>()?.is_some() {}
        Ok(Self::default())
    }
}
struct ContainerVisitor<T>(PhantomData<T>);
impl<'de, T: Container<'de>> Visitor<'de> for ContainerVisitor<T> {
    type Value = T;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("JSON facts")
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
        T::map(map)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<T, A::Error> {
        T::seq(seq)
    }
    fn visit_unit<E: serde::de::Error>(self) -> Result<T, E> {
        Ok(T::default())
    }
    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<T, E> {
        Ok(T::default())
    }
    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<T, E> {
        Ok(T::default())
    }
    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<T, E> {
        Ok(T::default())
    }
    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<T, E> {
        Ok(T::default())
    }
    fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<T, E> {
        Ok(T::default())
    }
}
fn container<'de, D: Deserializer<'de>, T: Container<'de>>(d: D) -> Result<T, D::Error> {
    d.deserialize_any(ContainerVisitor(PhantomData))
}
macro_rules! read_field {
    ($map:ident, typed) => {
        $map.next_value()?
    };
    ($map:ident, value($convert:expr)) => {
        ($convert)($map.next_value::<Value>()?)
    };
}
macro_rules! object {
    ($vis:vis $name:ident<$life:lifetime> { $($field:ident: $ty:ty = $default:expr => $kind:ident $(($convert:expr))?),* $(,)? }) => {
        $vis struct $name<$life> {
            $(pub $field: $ty,)*
            marker: PhantomData<&$life ()>,
        }
        impl Default for $name<'_> {
            fn default() -> Self { Self { $($field: $default,)* marker: PhantomData } }
        }
        impl<$life> Container<$life> for $name<$life> {
            fn map<A: MapAccess<$life>>(mut map: A) -> Result<Self, A::Error> {
                #[derive(Deserialize)]
                #[allow(non_camel_case_types)]
                #[serde(field_identifier)]
                enum Field { $($field,)* #[serde(other)] Unknown }
                let mut result = Self::default();
                while let Some(field) = map.next_key::<Field>()? {
                    match field {
                        $(Field::$field => result.$field = read_field!(map, $kind $(($convert))?),)*
                        Field::Unknown => { map.next_value::<Validate>()?; }
                    }
                }
                Ok(result)
            }
        }
        impl<$life> Deserialize<$life> for $name<$life> {
            fn deserialize<D: Deserializer<$life>>(d: D) -> Result<Self, D::Error> { container(d) }
        }
    };
}
fn number(v: Value) -> f64 {
    v.as_f64().unwrap_or(0.0)
}
fn flag(v: Value) -> bool {
    v.as_bool().unwrap_or(false)
}
fn unsigned(v: Value) -> Option<u64> {
    v.as_u64()
}
fn text(v: Value) -> Option<String> {
    if let Value::String(s) = v {
        Some(s)
    } else {
        None
    }
}

#[derive(Default)]
pub(super) struct Entries<'a>(pub Option<Vec<Entry<'a>>>);
impl<'de> Container<'de> for Entries<'de> {
    fn seq<A: SeqAccess<'de>>(mut seq: A) -> Result<Self, A::Error> {
        let mut entries = Vec::new();
        while let Some(entry) = seq.next_element()? {
            entries.push(entry);
        }
        Ok(Self(Some(entries)))
    }
}
impl<'de> Deserialize<'de> for Entries<'de> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        container(d)
    }
}
object!(pub(super) Gameplay<'a> { states: Entries<'a> = Entries::default() => typed });
object!(pub SoundId<'a> { id: Option<String> = None => value(text) });
object!(pub Sound<'a> {
    volume: f64 = 1.0 => value(|v: Value| v.as_f64().unwrap_or(1.0)),
    pitch: f64 = 1.0 => value(|v: Value| v.as_f64().unwrap_or(1.0)),
    r#break: SoundId<'a> = SoundId::default() => typed,
    step: SoundId<'a> = SoundId::default() => typed,
    place: SoundId<'a> = SoundId::default() => typed,
    hit: SoundId<'a> = SoundId::default() => typed,
    fall: SoundId<'a> = SoundId::default() => typed,
});
object!(pub Entry<'a> {
    id: Option<u64> = None => value(unsigned),
    emission: Value = Value::Null => typed,
    dampening: Value = Value::Null => typed,
    skylight_down: bool = false => value(flag),
    shape_occlusion: bool = false => value(flag),
    can_occlude: bool = false => value(flag),
    solid_render: bool = false => value(flag),
    hardness: Value = Value::Null => typed,
    requires_tool: bool = false => value(flag),
    replaceable: bool = false => value(flag),
    random_ticks: bool = false => value(flag),
    block_entity: bool = false => value(flag),
    liquid: bool = false => value(flag),
    ignited_by_lava: bool = false => value(flag),
    push: Option<String> = None => value(text),
    render_shape: Option<String> = None => value(text),
    full_collision: bool = false => value(flag),
    friction: f64 = 0.0 => value(number),
    explosion_resistance: f64 = 0.0 => value(number),
    item: Option<String> = None => value(text),
    sound: Sound<'a> = Sound::default() => typed,
    offset: bool = false => value(flag),
    outline_offset: Option<bool> = None => value(|v: Value| v.as_bool()),
    map_color: Option<u64> = None => value(unsigned),
    outline: Option<&'a RawValue> = None => typed,
    outline_edges: Option<&'a RawValue> = None => typed,
});

impl GameplayStateSource for Entry<'_> {
    fn flag(&self, name: &str) -> bool {
        match name {
            "replaceable" => self.replaceable,
            "random_ticks" => self.random_ticks,
            "solid_render" => self.solid_render,
            "liquid" => self.liquid,
            "block_entity" => self.block_entity,
            "ignited_by_lava" => self.ignited_by_lava,
            "can_occlude" => self.can_occlude,
            "full_collision" => self.full_collision,
            "skylight_down" => self.skylight_down,
            "requires_tool" => self.requires_tool,
            "shape_occlusion" => self.shape_occlusion,
            _ => false,
        }
    }
    fn unsigned(&self, name: &str) -> u64 {
        match name {
            "emission" => self.emission.as_u64().unwrap_or(0),
            "dampening" => self.dampening.as_u64().unwrap_or(0),
            _ => 0,
        }
    }
    fn number(&self, name: &str) -> f64 {
        match name {
            "hardness" => self.hardness.as_f64().unwrap_or(0.0),
            _ => 0.0,
        }
    }
    fn text(&self, name: &str) -> &str {
        match name {
            "push" => self.push.as_deref().unwrap_or(""),
            _ => "",
        }
    }
    fn sound_number(&self, name: &str) -> f64 {
        match name {
            "volume" => self.sound.volume,
            "pitch" => self.sound.pitch,
            _ => 1.0,
        }
    }
    fn sound_id(&self, name: &str) -> &str {
        match name {
            "place" => self.sound.place.id.as_deref().unwrap_or(""),
            "break" => self.sound.r#break.id.as_deref().unwrap_or(""),
            "fall" => self.sound.fall.id.as_deref().unwrap_or(""),
            _ => "",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_fields_keep_defaults_duplicates_and_wrong_type_behavior() -> serde_json::Result<()> {
        let input = r#"{"states":[null,[],{"id":0,"id":2,"emission":4.5,"dampening":"15",
            "hardness":-0.0,"skylight_down":true,"offset":true,"outline_offset":"true",
            "item":42,"render_shape":false,"sound":{"volume":null,"pitch":2,"break":{"id":"a\u0062"},
            "step":false,"hit":{"id":2}},"outline":[[0,1]],"unknown":{"nested":true}}]}"#;
        let parsed: Gameplay<'_> = serde_json::from_str(input)?;
        let entries = parsed.states.0.unwrap();
        assert_eq!(entries[0].id, None);
        assert_eq!(entries[1].id, None);
        let e = &entries[2];
        assert_eq!(e.id, Some(2));
        assert_eq!(e.emission.as_f64(), Some(4.5));
        assert_eq!(e.dampening.as_f64().unwrap_or(0.0), 0.0);
        assert_eq!(e.hardness.as_f64().unwrap().to_bits(), (-0.0f64).to_bits());
        assert!(e.skylight_down && e.outline_offset.unwrap_or(e.offset));
        assert_eq!(e.item, None);
        assert_eq!(e.render_shape, None);
        assert_eq!((e.sound.volume, e.sound.pitch), (1.0, 2.0));
        assert_eq!(e.sound.r#break.id.as_deref(), Some("ab"));
        assert_eq!(e.sound.step.id, None);
        assert_eq!(e.sound.hit.id, None);
        assert_eq!(e.outline.unwrap().get(), "[[0,1]]");
        for input in ["null", "[]", "{}", r#"{"states":null}"#, r#"{"states":{}}"#] {
            let parsed: Gameplay<'_> = serde_json::from_str(input)?;
            assert!(parsed.states.0.is_none());
        }
        for input in [
            r#"{"states":["#,
            r#"{"states":[{"id":1e400}]}"#,
            "{} trailing",
            r#"{"unknown":1e400}"#,
        ] {
            let before = serde_json::from_str::<Value>(input).err().unwrap();
            let after = serde_json::from_str::<Gameplay<'_>>(input).err().unwrap();
            assert_eq!(before.classify(), after.classify());
        }
        Ok(())
    }

    #[test]
    fn raw_shape_capture_keeps_original_json_errors() {
        let deep = format!("{}0{}", "[".repeat(130), "]".repeat(130));
        let inputs = [
            br#"{"states":[{"outline":[[1e400]],"outline":[]}]}"#.to_vec(),
            format!("{{\"states\":[{{\"outline\":{deep}}}]}}").into_bytes(),
            br#"{"states":[{"outline":[[0]]}]} trailing"#.to_vec(),
            b"{\"states\":[{\"outline\":[[\"\xff\"]]}]}".to_vec(),
        ];
        for input in inputs {
            let old = serde_json::from_slice::<Value>(&input).err().unwrap();
            let new = serde_json::from_slice::<Validate>(&input).err().unwrap();
            assert_eq!(
                (old.classify(), old.line(), old.column()),
                (new.classify(), new.line(), new.column())
            );
        }
    }

    #[test]
    fn level_fields_match_the_value_reader() {
        let bytes = br#"{"states":[null,{"emission":4.5,"dampening":"bad","hardness":false,
            "push":"PUSH","sound":{"pitch":2.0,"place":{"id":"one"},"fall":"bad"}},
            {"replaceable":false,"replaceable":true,"random_ticks":true,"solid_render":true,
            "liquid":true,"block_entity":true,"ignited_by_lava":true,"can_occlude":true,
            "full_collision":true,"skylight_down":true,"requires_tool":true,"shape_occlusion":true,
            "hardness":-0.0,"emission":15,"dampening":2,"sound":{"volume":0.25,
            "break":{"id":"a\u0062"},"fall":{"id":"z"}}}]}"#;
        let original: Value = serde_json::from_slice(bytes).unwrap();
        let decoded = decode(bytes).unwrap().unwrap();
        assert_eq!(decoded.len(), original["states"].as_array().unwrap().len());
        for (a, b) in original["states"].as_array().unwrap().iter().zip(&decoded) {
            for key in [
                "replaceable",
                "random_ticks",
                "solid_render",
                "liquid",
                "block_entity",
                "ignited_by_lava",
                "can_occlude",
                "full_collision",
                "skylight_down",
                "requires_tool",
                "shape_occlusion",
            ] {
                assert_eq!(a.flag(key), b.flag(key), "{key}");
            }
            for key in ["emission", "dampening"] {
                assert_eq!(a.unsigned(key), b.unsigned(key));
            }
            assert_eq!(
                a.number("hardness").to_bits(),
                b.number("hardness").to_bits()
            );
            assert_eq!(a.text("push"), b.text("push"));
            for key in ["volume", "pitch"] {
                assert_eq!(a.sound_number(key), b.sound_number(key));
            }
            for key in ["place", "break", "fall"] {
                assert_eq!(a.sound_id(key), b.sound_id(key));
            }
        }
        assert!(
            decode(br#"{"states":[{}],"states":null}"#)
                .unwrap()
                .is_none()
        );
        assert!(decode(br#"{"states":[{"outline":[1e400]}]}"#).is_err());
    }
}
