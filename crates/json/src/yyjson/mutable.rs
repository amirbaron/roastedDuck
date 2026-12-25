//! Mutable JSON values (`yyjson_mut_val`) and RFC 7386 merge patches
//! (`yyjson_mut_merge_patch`).

use super::{Doc, ValId, ValType, tag};

/// A JSON value that owns its contents. Objects keep their keys in insertion order and may
/// hold duplicate keys, like yyjson.
#[derive(Debug, PartialEq)]
pub enum MutVal {
    Null,
    Bool(bool),
    UInt(u64),
    SInt(i64),
    Real(f64),
    /// A number kept as its text (bignums, `NaN`, `Infinity`).
    Raw(Vec<u8>),
    Str(Vec<u8>),
    Arr(Vec<MutVal>),
    Obj(Vec<(Vec<u8>, MutVal)>),
}

/// How many levels below a dropped value [`MutVal`]'s drop takes apart by recursing; deeper
/// levels wait on a list, so dropping a value never recurses deeper than this, however deep
/// it nests.
const DROP_RECURSION: usize = 64;

impl Drop for MutVal {
    /// A container's drop recurses into the values below it, as deep as they nest. A value
    /// whose children nest no further drops as it is; otherwise its levels are taken apart
    /// here, bottom up, recursing at most [`DROP_RECURSION`] levels: the rest goes on a list
    /// that is taken apart the same way.
    fn drop(&mut self) {
        if !self.nests() {
            return;
        }
        let mut deeper = Vec::new();
        self.take_apart(0, &mut deeper);
        while let Some(mut value) = deeper.pop() {
            value.take_apart(0, &mut deeper);
        }
    }
}

impl MutVal {
    /// Whether a value below this one has values below it.
    fn nests(&self) -> bool {
        let nonempty = |value: &MutVal| match value {
            MutVal::Arr(items) => !items.is_empty(),
            MutVal::Obj(pairs) => !pairs.is_empty(),
            _ => false,
        };
        match self {
            MutVal::Arr(items) => items.iter().any(nonempty),
            MutVal::Obj(pairs) => pairs.iter().any(|(_, value)| nonempty(value)),
            _ => false,
        }
    }

    /// Drops the values below this one, `depth` levels below the value being dropped,
    /// bottom up: each is emptied before it is dropped, so its own drop has nothing to do.
    /// The values at [`DROP_RECURSION`] levels go to `deeper` instead.
    fn take_apart(&mut self, depth: usize, deeper: &mut Vec<MutVal>) {
        match self {
            MutVal::Arr(items) => {
                for child in items.iter_mut() {
                    child.take_apart_below(depth, deeper);
                }
                items.clear();
            }
            MutVal::Obj(pairs) => {
                for (_, child) in pairs.iter_mut() {
                    child.take_apart_below(depth, deeper);
                }
                pairs.clear();
            }
            _ => {}
        }
    }

    /// [`MutVal::take_apart`] of this value, a child of one `depth` levels below the value
    /// being dropped, if it nests.
    fn take_apart_below(&mut self, depth: usize, deeper: &mut Vec<MutVal>) {
        if !self.nests() {
            return;
        }
        if depth + 1 < DROP_RECURSION {
            self.take_apart(depth + 1, deeper);
        } else {
            deeper.push(std::mem::replace(self, MutVal::Null));
        }
    }
}

impl Clone for MutVal {
    /// A deep copy (`yyjson_mut_val_mut_copy`), on a stack that grows as deep as the value
    /// nests.
    fn clone(&self) -> Self {
        self.clone_at(0)
    }
}

impl MutVal {
    fn clone_at(&self, depth: usize) -> Self {
        roastedduck_common::stack::grow_every(depth, || match self {
            Self::Null => Self::Null,
            Self::Bool(b) => Self::Bool(*b),
            Self::UInt(u) => Self::UInt(*u),
            Self::SInt(i) => Self::SInt(*i),
            Self::Real(r) => Self::Real(*r),
            Self::Raw(raw) => Self::Raw(raw.clone()),
            Self::Str(s) => Self::Str(s.clone()),
            Self::Arr(items) => Self::Arr(items.iter().map(|item| item.clone_at(depth + 1)).collect()),
            Self::Obj(pairs) => Self::Obj(
                pairs
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone_at(depth + 1)))
                    .collect(),
            ),
        })
    }

    /// A deep copy of value `v` of `doc` (`yyjson_val_mut_copy`).
    pub fn from_doc(doc: &Doc<'_>, v: ValId) -> Self {
        Self::from_doc_at(doc, v, 0)
    }

    /// [`MutVal::from_doc`] of a value `depth` levels below the copied one, on a stack that
    /// grows where it runs low.
    fn from_doc_at(doc: &Doc<'_>, v: ValId, depth: usize) -> Self {
        roastedduck_common::stack::grow_every(depth, || Self::from_doc_level(doc, v, depth))
    }

    fn from_doc_level(doc: &Doc<'_>, v: ValId, depth: usize) -> Self {
        match doc.get_type(v) {
            ValType::Raw => Self::Raw(doc.str(v).to_vec()),
            ValType::Str => Self::Str(doc.str(v).to_vec()),
            ValType::Num => match doc.tag(v) {
                tag::REAL => Self::Real(doc.get_real(v)),
                tag::SINT => Self::SInt(doc.get_sint(v)),
                _ => Self::UInt(doc.get_uint(v)),
            },
            ValType::Bool => Self::Bool(doc.get_bool(v)),
            ValType::Null | ValType::None => Self::Null,
            ValType::Arr => Self::Arr(
                doc.arr_iter(v)
                    .map(|item| Self::from_doc_at(doc, item, depth + 1))
                    .collect(),
            ),
            ValType::Obj => Self::Obj(
                doc.obj_iter(v)
                    .map(|(key, value)| (doc.str(key).to_vec(), Self::from_doc_at(doc, value, depth + 1)))
                    .collect(),
            ),
        }
    }

    /// The value of the first key equal to `key` (`yyjson_mut_obj_getn`).
    pub fn obj_get(&self, key: &[u8]) -> Option<&MutVal> {
        match self {
            Self::Obj(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, value)| value),
            _ => None,
        }
    }

    /// Appends the value as minified JSON.
    pub fn write(&self, out: &mut Vec<u8>) {
        super::write::write_mut(out, self);
    }
}

/// `yyjson_mut_merge_patch`: applies `patch` to `orig` (RFC 7386). DuckDB 2.0.1's
/// `MergePatch` walks with an explicit stack; this recursion grows the stack instead.
pub fn merge_patch(orig: Option<&MutVal>, patch: &MutVal) -> MutVal {
    roastedduck_common::stack::grow(|| merge_patch_level(orig, patch))
}

fn merge_patch_level(orig: Option<&MutVal>, patch: &MutVal) -> MutVal {
    let MutVal::Obj(patch_pairs) = patch else {
        return patch.clone();
    };
    let mut builder = Vec::new();
    let orig = orig.filter(|orig| matches!(orig, MutVal::Obj(_)));
    if let Some(MutVal::Obj(orig_pairs)) = orig {
        for (key, value) in orig_pairs {
            if patch.obj_get(key).is_none() {
                builder.push((key.clone(), value.clone()));
            }
        }
    }
    for (key, patch_value) in patch_pairs {
        if matches!(patch_value, MutVal::Null) {
            continue;
        }
        let orig_value = orig.and_then(|orig| orig.obj_get(key));
        builder.push((key.clone(), merge_patch(orig_value, patch_value)));
    }
    MutVal::Obj(builder)
}
