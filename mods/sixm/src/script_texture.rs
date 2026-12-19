//! `texture.*` for client scripts: a resource's picture on a world texture
//! (a sign, a billboard), seen by this player only. It needs a runner with
//! the texture override patch (`larp_texture_*` exports, `crate::texture`);
//! elsewhere every call answers nil and why.
//!
//! A target is a texture id `"<path hash>:<index>"` (find one with F9
//! `tex pick`), the texture's name as the game knows it (`"givemechecker"`)
//! or that name's 64-bit hash (`"0x5d7a3a87cc19967d"`), a list of them, or
//! a pair `{near = id, far = id}` (a thing's close-up texture and its far
//! model's). An image is a bundle file holding a BMP (uncompressed, 24 or 32
//! bits) as base64 text, the bundle being text only; with a pair,
//! `{near = file, far = file}` gives the far model its own picture.
//!
//! What a resource painted is given back when it stops, unless someone
//! painted it since: the newer picture stays (`crate::texture::Holder`). A
//! request is checked whole, every picture decoded, before anything is
//! painted.

use std::collections::BTreeMap;

use base64::Engine;
use mlua::{Lua, Value};

use std::sync::Arc;

use crate::texture::{Holder, Id, Paint, Picture, bmp, held_by, target_id};

/// Textures one resource may hold painted at once.
const MOST_IDS: usize = 64;
/// The largest picture, a side.
const MOST_SIDE: u32 = 2048;

/// What a target names: (id, its role: "near", "far" or "").
#[derive(Debug, PartialEq)]
pub(crate) struct Ids(pub Vec<((u32, u32), &'static str)>);

fn id(text: &str) -> Result<(u32, u32), String> {
    target_id(text)
}

/// Adds one id to a target, refusing at the first past [`MOST_IDS`], so a
/// long list is not read to its end.
fn add(
    out: &mut Vec<((u32, u32), &'static str)>,
    id: (u32, u32),
    role: &'static str,
) -> Result<(), String> {
    if out.len() == MOST_IDS {
        return Err(format!("more than {MOST_IDS} textures"));
    }
    out.push((id, role));
    Ok(())
}

fn target(v: &Value) -> Result<Ids, String> {
    match v {
        Value::String(s) => Ok(Ids(vec![(
            id(&s.to_str().map_err(|e| e.to_string())?)?,
            "",
        )])),
        Value::Table(t) => {
            let near: Option<String> = t.get("near").map_err(|e| e.to_string())?;
            let far: Value = t.get("far").map_err(|e| e.to_string())?;
            if near.is_some() || !far.is_nil() {
                let mut out = Vec::new();
                if let Some(n) = near {
                    out.push((id(&n)?, "near"));
                }
                // One far model's id, or a list of them (a sign with several).
                match far {
                    Value::Nil => {}
                    Value::String(f) => {
                        out.push((id(&f.to_str().map_err(|e| e.to_string())?)?, "far"))
                    }
                    Value::Table(fs) => {
                        for f in fs.sequence_values::<String>() {
                            add(&mut out, id(&f.map_err(|e| e.to_string())?)?, "far")?;
                        }
                    }
                    _ => return Err("far is an id or a list of ids".into()),
                }
                return Ok(Ids(out));
            }
            let mut out = Vec::new();
            for item in t.clone().sequence_values::<String>() {
                add(&mut out, id(&item.map_err(|e| e.to_string())?)?, "")?;
            }
            if out.is_empty() {
                return Err("an empty target".into());
            }
            Ok(Ids(out))
        }
        _ => Err(
            "a target is an id, a texture name or 0x hash, a list of them or {near=, far=}".into(),
        ),
    }
}

/// A bundle file's picture: base64 (an optional `data:...;base64,` first)
/// of a BMP, as RGBA rows.
pub(crate) fn picture(text: &str) -> Result<(u32, u32, Vec<u8>), String> {
    let text = text.trim();
    let text = text.split_once(";base64,").map_or(text, |(_, b)| b);
    let clean: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    // The largest BMP of that size: a header with masks, then 32-bit rows.
    let most = 4 * (138 + 4 * (MOST_SIDE as usize).pow(2)) / 3 + 4;
    if clean.len() > most {
        return Err(format!("larger than a {MOST_SIDE} a side BMP"));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(clean)
        .map_err(|e| format!("not base64: {e}"))?;
    bmp(&bytes, MOST_SIDE)
}

fn holder(resource: &str) -> Holder {
    Holder::Resource(resource.to_string())
}

/// Gives back every texture `resource` still holds (it stopped). One the
/// runner fails to give back is tried again later.
pub(crate) fn release(resource: &str) {
    let who = holder(resource);
    let _ = crate::texture::give_back(&held_by(&who), Some(&who));
}

/// The pictures a request names, each with the textures it goes on, all
/// decoded: the whole request is checked before anything is painted.
fn plan(
    ids: Ids,
    image: &Value,
    files: &BTreeMap<String, String>,
) -> Result<Vec<(String, Vec<Id>, (u32, u32, Vec<u8>))>, String> {
    let file_of = |role: &str| -> Result<String, String> {
        match image {
            Value::String(s) => Ok(s.to_str().map_err(|e| e.to_string())?.to_string()),
            Value::Table(i) => {
                if role.is_empty() {
                    return Err("{near=, far=} pictures need a {near=, far=} target".into());
                }
                let f: Option<String> = i.get(role).map_err(|e| e.to_string())?;
                f.ok_or_else(|| format!("no {role} picture"))
            }
            _ => Err("a picture is a bundle file (base64 BMP) or {near=, far=}".into()),
        }
    };
    let mut groups: Vec<(String, Vec<Id>)> = Vec::new();
    for (id, role) in ids.0 {
        let file = file_of(role)?;
        match groups.iter_mut().find(|(f, _)| *f == file) {
            Some((_, g)) => g.push(id),
            None => groups.push((file, vec![id])),
        }
    }
    groups
        .into_iter()
        .map(|(file, ids)| {
            let text = files
                .get(&file)
                .ok_or_else(|| format!("{file}: not in the resource's files"))?;
            let picture = picture(text).map_err(|e| format!("{file}: {e}"))?;
            Ok((file, ids, picture))
        })
        .collect()
}

/// `texture.replace(target, picture)` for resource `owner`, its bundle `files`.
pub(crate) fn replace(
    lua: &Lua,
    owner: &str,
    files: &BTreeMap<String, String>,
    t: Value,
    image: Value,
) -> mlua::Result<mlua::MultiValue> {
    let answer = (|| -> Result<usize, String> {
        let ids = target(&t)?;
        let who = holder(owner);
        let mine = held_by(&who);
        let more = ids.0.iter().filter(|(i, _)| !mine.contains(i)).count();
        if mine.len() + more > MOST_IDS {
            return Err(format!(
                "a resource holds at most {MOST_IDS} textures painted"
            ));
        }
        let paints: Vec<Paint> = plan(ids, &image, files)?
            .into_iter()
            .map(|(_, ids, (width, height, rgba))| Paint {
                ids,
                picture: Arc::new(Picture {
                    width,
                    height,
                    rgba,
                }),
            })
            .collect();
        Ok(crate::texture::paint(&who, &paints)?.max(0) as usize)
    })();
    answer_lua(lua, answer)
}

/// `texture.clear(target?)` for resource `owner`: only what it still holds.
pub(crate) fn clear(lua: &Lua, owner: &str, t: Value) -> mlua::Result<mlua::MultiValue> {
    let answer = (|| -> Result<usize, String> {
        let who = holder(owner);
        let ids: Vec<Id> = match t {
            Value::Nil => held_by(&who),
            t => target(&t)?.0.into_iter().map(|(k, _)| k).collect(),
        };
        crate::texture::give_back(&ids, Some(&who))
    })();
    answer_lua(lua, answer)
}

/// A number, or nil and why.
fn answer_lua(lua: &Lua, answer: Result<usize, String>) -> mlua::Result<mlua::MultiValue> {
    use mlua::IntoLuaMulti;
    match answer {
        Ok(n) => n.into_lua_multi(lua),
        Err(why) => (Value::Nil, why).into_lua_multi(lua),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_and_pictures() {
        assert_eq!(id("d0078bc8:12116").unwrap(), (0xd007_8bc8, 12116));
        assert_eq!(id(" d0078bc8:12116 ").unwrap(), (0xd007_8bc8, 12116));
        // A name is looked up in the game's texture list, not there in tests.
        assert!(id("nope").is_err());
        assert!(id("no pe").is_err());
        // A 1x1 24-bit BMP, red.
        let mut b = vec![0u8; 58];
        b[0..2].copy_from_slice(b"BM");
        b[10] = 54;
        b[14] = 40;
        b[18] = 1;
        b[22] = 1;
        b[26] = 1;
        b[28] = 24;
        b[54..57].copy_from_slice(&[0, 0, 255]);
        let text = format!(
            "data:image/bmp;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&b)
        );
        let (w, h, rgba) = picture(&text).unwrap();
        assert_eq!((w, h), (1, 1));
        assert_eq!(&rgba[..4], &[255, 0, 0, 255]);
        assert!(picture("!!!").is_err());
    }

    #[test]
    fn a_request_is_checked_whole_before_painting() {
        let lua = Lua::new();
        let pair: Value = lua
            .load(r#"return {near = "d0078bc8:12116", far = {"e9236582:14228", "0ef4382c:2095"}}"#)
            .eval()
            .unwrap();
        let pictures: Value = lua
            .load(r#"return {near = "near.b64", far = "far.b64"}"#)
            .eval()
            .unwrap();
        let mut b = vec![0u8; 54];
        b[0..2].copy_from_slice(b"BM");
        b[10] = 54;
        b[18] = 1;
        b[22] = 1;
        b[28] = 24;
        b.extend_from_slice(&[0, 0, 255, 0]);
        let good = base64::engine::general_purpose::STANDARD.encode(&b);
        let mut files = BTreeMap::from([
            ("near.b64".to_string(), good.clone()),
            ("far.b64".to_string(), "not a picture".to_string()),
        ]);
        // A bad far picture fails the whole request, before any paint.
        let why = plan(target(&pair).unwrap(), &pictures, &files).unwrap_err();
        assert!(why.starts_with("far.b64:"), "{why}");
        files.remove("far.b64");
        assert!(plan(target(&pair).unwrap(), &pictures, &files).is_err());
        // A good one: one picture per file, the far ids together.
        files.insert("far.b64".into(), good);
        let p = plan(target(&pair).unwrap(), &pictures, &files).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[1].1, vec![(0xe923_6582, 14228), (0x0ef4_382c, 2095)]);
        // Larger than the script's limit: refused while decoding.
        let mut big = b.clone();
        big[18..22].copy_from_slice(&(MOST_SIDE as i32 + 1).to_le_bytes());
        let big = base64::engine::general_purpose::STANDARD.encode(&big);
        assert!(picture(&big).unwrap_err().contains("a side"));
    }

    #[test]
    fn a_long_target_is_refused_at_the_limit() {
        let lua = Lua::new();
        // Ids past the limit are not even read: the bad ones there would
        // give another error.
        let long: Value = lua
            .load(
                r#"local t = {}
                for i = 1, 100000 do t[i] = i <= 65 and ("1:" .. i) or "bad" end
                return t"#,
            )
            .eval()
            .unwrap();
        assert_eq!(target(&long).unwrap_err(), "more than 64 textures");
        let far: Value = lua
            .load(
                r#"local f = {}
                for i = 1, 100000 do f[i] = i <= 64 and ("1:" .. i) or "bad" end
                return {near = "2:1", far = f}"#,
            )
            .eval()
            .unwrap();
        assert_eq!(target(&far).unwrap_err(), "more than 64 textures");
        let just: Value = lua
            .load(r#"local t = {} for i = 1, 64 do t[i] = "1:" .. i end return t"#)
            .eval()
            .unwrap();
        assert_eq!(target(&just).unwrap().0.len(), 64);
    }

    #[test]
    fn lua_targets() {
        let lua = Lua::new();
        let pair: Value = lua
            .load(r#"return {near = "d0078bc8:12116", far = "e9236582:14228"}"#)
            .eval()
            .unwrap();
        assert_eq!(target(&pair).unwrap().0.len(), 2);
        let lods: Value = lua
            .load(r#"return {near = "d0078bc8:12116", far = {"e9236582:14228", "0ef4382c:2095"}}"#)
            .eval()
            .unwrap();
        assert_eq!(target(&lods).unwrap().0[2], ((0x0ef4_382c, 2095), "far"));
        let list: Value = lua
            .load(r#"return {"d0078bc8:12116", "0ef4382c:2095"}"#)
            .eval()
            .unwrap();
        assert_eq!(target(&list).unwrap().0[1], ((0x0ef4_382c, 2095), ""));
        let empty: Value = lua.load("return {}").eval().unwrap();
        assert!(target(&empty).is_err());
    }
}
