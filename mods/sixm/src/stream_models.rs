//! Models a server sends as files: `.s6mo` in a resource's `stream/` folder.
//!
//! The download checked each file whole ([`larp_net::streams::model`]); it is read and checked
//! again here, then given to own models in the shape a resource's `models =` files have, so own
//! models apply every one of their own rules to it as well. The game never reads the file.
//!
//! They stay in use while the player is on the server: a server's changed files reach players when
//! they join again, as its textures do. They go when the player leaves.

use std::collections::BTreeMap;
use std::sync::Mutex;

use larp_net::streams::{Kind, Staged, kind, model};

/// The model files of each resource given so far on this server: resource -> path -> text.
static GIVEN: Mutex<BTreeMap<String, BTreeMap<String, String>>> = Mutex::new(BTreeMap::new());

/// The owner own models know a resource's model files by, apart from its `models =` files (which
/// own models know by the resource's name), so that neither takes the other's place.
pub(crate) fn owner(resource: &str) -> String {
    format!("{resource} (files)")
}

/// The models among what was staged, and the rest.
pub(crate) fn split(staged: Vec<Staged>) -> (Vec<Staged>, Vec<Staged>) {
    staged
        .into_iter()
        .partition(|s| kind(&s.path) == Some(Kind::Model))
}

#[derive(serde::Serialize)]
struct Sent<'a> {
    version: u8,
    parts: Vec<SentPart<'a>>,
}
#[derive(serde::Serialize)]
struct SentPart<'a> {
    part: u16,
    lod: u8,
    low: [f32; 3],
    high: [f32; 3],
    points: (u32, String),
    triangles: (u32, String),
    corners: Vec<[f32; 6]>,
    faces: &'a [[u32; 3]],
}

fn hex(b: &[u8; 32]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A model file's parts as the text of a `models =` file (version 1), which own models read.
pub(crate) fn text(parts: &[model::Part]) -> String {
    let sent = Sent {
        version: 1,
        parts: parts
            .iter()
            .map(|p| SentPart {
                part: p.part,
                lod: p.lod,
                low: p.low,
                high: p.high,
                points: (p.vertices.len, hex(&p.vertices.sha256)),
                triangles: (p.indices.len, hex(&p.indices.sha256)),
                corners: p
                    .corners
                    .iter()
                    .map(|c| {
                        [
                            c.position[0],
                            c.position[1],
                            c.position[2],
                            c.normal[0],
                            c.normal[1],
                            c.normal[2],
                        ]
                    })
                    .collect(),
                faces: &p.triangles,
            })
            .collect(),
    };
    serde_json::to_string(&sent).unwrap_or_default()
}

/// One staged model file, read and checked again: its text for own models.
fn load(s: &Staged) -> Result<String, String> {
    use std::io::Read;
    let max = Kind::Model.max();
    let mut bytes = Vec::new();
    std::fs::File::open(&s.file)
        .and_then(|f| f.take(max + 1).read_to_end(&mut bytes))
        .map_err(|e| format!("not read: {e}"))?;
    let parts = model::read(&bytes)?;
    Ok(text(&parts))
}

/// Gives the models that finished downloading to own models, with the earlier ones of the same
/// resources.
pub(crate) fn take(m: &larp_mod_api::Mod, models: Vec<Staged>) {
    if models.is_empty() {
        return;
    }
    let mut given = GIVEN.lock().unwrap_or_else(|e| e.into_inner());
    let mut changed = Vec::new();
    for s in &models {
        match load(s) {
            Ok(text) => {
                given
                    .entry(s.resource.clone())
                    .or_default()
                    .insert(s.path.clone(), text);
                if !changed.contains(&s.resource) {
                    changed.push(s.resource.clone());
                }
            }
            Err(e) => m.log(&format!(
                "models: [{}] {}: not used: {e}",
                s.resource, s.path
            )),
        }
    }
    for resource in changed {
        let files: Vec<(String, String)> = given[&resource]
            .iter()
            .map(|(p, t)| (p.clone(), t.clone()))
            .collect();
        give(m, &resource, &files);
    }
}

#[cfg(windows)]
fn give(m: &larp_mod_api::Mod, resource: &str, files: &[(String, String)]) {
    let refs: Vec<(&String, &String)> = files.iter().map(|(p, t)| (p, t)).collect();
    crate::own_models::serve(m, &owner(resource), &refs);
}

#[cfg(not(windows))]
fn give(m: &larp_mod_api::Mod, resource: &str, files: &[(String, String)]) {
    m.log(&format!(
        "models: [{resource}] {} file(s) kept, not used: not Windows",
        files.len()
    ));
}

/// The player left the server: its model files are no longer used. (Own models let go of every
/// server's models when the player leaves.)
pub(crate) fn left() {
    GIVEN.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use larp_net::streams::model::{Corner, Fingerprint, Part};

    fn part() -> Part {
        let c = |position: [f32; 3], normal: [f32; 3]| Corner {
            position,
            normal,
            rgba: [255; 4],
        };
        Part {
            lod: 1,
            part: 3,
            vertices: Fingerprint {
                sha256: [0xAB; 32],
                len: 2400,
            },
            indices: Fingerprint {
                sha256: [0x0C; 32],
                len: 672,
            },
            low: [-0.418, -0.418, 0.],
            high: [0.418, 0.418, 2.234],
            corners: vec![
                c([0., 0., 0.], [0., 0., 1.]),
                c([0.1, 0.2, 0.3], [0., 1., 0.]),
                c([0.4, -0.4, 2.234], [1., 0., 0.]),
            ],
            triangles: vec![[0, 1, 2]],
        }
    }

    #[test]
    fn a_model_file_becomes_the_text_own_models_take() {
        let t: serde_json::Value = serde_json::from_str(&text(&[part()])).unwrap();
        // The shape of a `models =` file, as docs/modding/own-models.md gives it.
        assert_eq!(t["version"], 1);
        let p = &t["parts"][0];
        assert_eq!((p["part"].as_u64(), p["lod"].as_u64()), (Some(3), Some(1)));
        assert_eq!(p["points"][0], 2400);
        assert_eq!(p["points"][1], "ab".repeat(32));
        assert_eq!(p["triangles"][1], "0c".repeat(32));
        assert_eq!(p["faces"], serde_json::json!([[0, 1, 2]]));
        assert_eq!(
            p.as_object().unwrap().len(),
            8,
            "no field own models would refuse"
        );
        // Every number comes back as the same f32.
        let corner: Vec<f32> = serde_json::from_value(p["corners"][2].clone()).unwrap();
        assert_eq!(corner, [0.4, -0.4, 2.234, 1., 0., 0.]);
        let high: [f32; 3] = serde_json::from_value(p["high"].clone()).unwrap();
        assert_eq!(high, [0.418, 0.418, 2.234]);
    }

    #[test]
    fn only_model_files_are_split_off() {
        let s = |path: &str| Staged {
            resource: "r".into(),
            path: path.into(),
            hash: "0".repeat(64),
            file: "x".into(),
        };
        let (models, rest) = split(vec![
            s("a.ztd"),
            s("b.s6mo"),
            s("music/c.opus"),
            s("d/E.S6MO"),
        ]);
        assert_eq!(
            models.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(),
            ["b.s6mo", "d/E.S6MO"]
        );
        assert_eq!(
            rest.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(),
            ["a.ztd", "music/c.opus"]
        );
    }

    #[test]
    fn a_bad_file_on_disk_is_not_read_as_a_model() {
        let dir = std::env::temp_dir().join(format!("sixm-stream-models-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = model::encode(&[part()]).unwrap();
        let at = dir.join("m");
        std::fs::write(&at, &good).unwrap();
        let staged = Staged {
            resource: "r".into(),
            path: "a.s6mo".into(),
            hash: "0".repeat(64),
            file: at.clone(),
        };
        assert_eq!(load(&staged).unwrap(), text(&[part()]));
        // Changed in the cache after it was checked: checked again, refused.
        std::fs::write(&at, &good[..good.len() - 1]).unwrap();
        assert!(load(&staged).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
