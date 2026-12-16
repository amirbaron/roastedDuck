//! JSON pointers (RFC 6901): `unsafe_yyjson_ptr_getx`, and the mutable-value operations
//! `unsafe_yyjson_mut_ptr_getx`, `_putx`, `_replacex` and `_removex`.

use super::{Doc, MutVal, ValId, ValType};

impl Token<'_> {
    /// `ptr_new_key`: the token with its escapes resolved.
    fn unescaped(&self) -> Vec<u8> {
        let mut key = Vec::with_capacity(self.len());
        let mut bytes = self.text.iter();
        while let Some(&c) = bytes.next() {
            if c == b'~' {
                key.push(if bytes.next() == Some(&b'0') { b'~' } else { b'/' });
            } else {
                key.push(c);
            }
        }
        key
    }
}

/// The tokens of the pointer `ptr` (non-empty, starting with `/`); `None` on a syntax
/// error.
fn tokens(ptr: &[u8]) -> Option<Vec<Token<'_>>> {
    let mut rest = ptr;
    let mut tokens = Vec::new();
    while !rest.is_empty() {
        tokens.push(next_token(&mut rest)?);
    }
    Some(tokens)
}

/// `ptr_mut_obj_get`: the position of the first key equal to the token.
fn mut_obj_get(pairs: &[(Vec<u8>, MutVal)], token: &Token<'_>) -> Option<usize> {
    pairs.iter().position(|(key, _)| token.equals(key))
}

/// `ptr_mut_arr_get`: the position of the element, and whether the token addresses the
/// position after the last element (`-`, or the length).
fn mut_arr_get(len: usize, token: &Token<'_>) -> (Option<usize>, bool) {
    if len == 0 {
        let last = token.len() == 1 && matches!(token.text.first(), Some(b'0' | b'-'));
        return (None, last);
    }
    let Some(index) = token.index() else {
        return (None, false);
    };
    let last = index == len || index == usize::MAX;
    ((index < len).then_some(index), last)
}

fn child(container: &MutVal, position: usize) -> &MutVal {
    match container {
        MutVal::Obj(pairs) => &pairs[position].1,
        MutVal::Arr(elements) => &elements[position],
        _ => unreachable!("a resolved pointer step is in a container"),
    }
}

fn child_mut(container: &mut MutVal, position: usize) -> &mut MutVal {
    match container {
        MutVal::Obj(pairs) => &mut pairs[position].1,
        MutVal::Arr(elements) => &mut elements[position],
        _ => unreachable!("a resolved pointer step is in a container"),
    }
}

fn descend<'a>(root: &'a mut MutVal, positions: &[usize]) -> &'a mut MutVal {
    positions.iter().fold(root, |value, &position| child_mut(value, position))
}

/// `yyjson_mut_obj_put`: replaces the value of the first `key` (removing the others), or
/// appends the pair; with no value, removes every `key`.
pub fn obj_put(pairs: &mut Vec<(Vec<u8>, MutVal)>, key: &[u8], value: Option<MutVal>) {
    let mut value = value;
    let mut replaced = false;
    pairs.retain_mut(|(existing, slot)| {
        if existing.as_slice() != key {
            return true;
        }
        if !replaced && let Some(new_value) = value.take() {
            *slot = new_value;
            replaced = true;
            return true;
        }
        false
    });
    if let Some(value) = value {
        pairs.push((key.to_vec(), value));
    }
}

/// `unsafe_yyjson_mut_ptr_getx`: the positions leading to the value at `ptr` below `root`.
pub fn mut_ptr_get(root: &MutVal, ptr: &[u8]) -> Option<Vec<usize>> {
    let tokens = tokens(ptr)?;
    let mut positions = Vec::with_capacity(tokens.len());
    let mut value = root;
    for token in &tokens {
        let position = match value {
            MutVal::Obj(pairs) => mut_obj_get(pairs, token),
            MutVal::Arr(elements) => mut_arr_get(elements.len(), token).0,
            _ => None,
        }?;
        positions.push(position);
        value = child(value, position);
    }
    Some(positions)
}

/// `unsafe_yyjson_mut_ptr_putx`: sets (`insert_new` false: replaces an existing value or
/// adds a missing object key) or adds (`insert_new`: inserts into arrays, always adds
/// object keys) `new_val` at `ptr`, creating missing parents as objects when
/// `create_parent` is set. Nothing changes unless the whole operation succeeds.
pub fn mut_ptr_put(
    root: &mut MutVal,
    ptr: &[u8],
    new_val: MutVal,
    create_parent: bool,
    insert_new: bool,
) -> bool {
    let Some(tokens) = tokens(ptr) else {
        return false;
    };
    let Some(last) = tokens.len().checked_sub(1) else {
        return false;
    };
    // Skip the parents that exist.
    let mut positions = Vec::new();
    let mut container: &MutVal = root;
    let mut index = 0;
    let (found, idx_is_last) = loop {
        let token = &tokens[index];
        let (found, idx_is_last) = match container {
            MutVal::Obj(pairs) => (mut_obj_get(pairs, token), false),
            MutVal::Arr(elements) => mut_arr_get(elements.len(), token),
            _ => return false,
        };
        let Some(position) = found else {
            break (None, idx_is_last);
        };
        if index == last {
            break (Some(position), idx_is_last);
        }
        positions.push(position);
        container = child(container, position);
        index += 1;
    };
    let container = descend(root, &positions);
    if index != last {
        // Create the missing parents (as objects); they are attached once complete.
        if !create_parent {
            return false;
        }
        if matches!(container, MutVal::Arr(_)) && !(idx_is_last && insert_new) {
            return false;
        }
        let mut chain = MutVal::Obj(vec![(tokens[last].unescaped(), new_val)]);
        for token in tokens[index + 1..last].iter().rev() {
            chain = MutVal::Obj(vec![(token.unescaped(), chain)]);
        }
        match container {
            MutVal::Arr(elements) => elements.push(chain),
            MutVal::Obj(pairs) => pairs.push((tokens[index].unescaped(), chain)),
            _ => return false,
        }
        return true;
    }
    match container {
        MutVal::Obj(pairs) => match found {
            Some(position) if !insert_new => {
                let key = pairs[position].0.clone();
                obj_put(pairs, &key, Some(new_val));
            }
            _ => pairs.push((tokens[last].unescaped(), new_val)),
        },
        MutVal::Arr(elements) => match (insert_new, found) {
            (true, Some(position)) => elements.insert(position, new_val),
            (true, None) if idx_is_last => elements.push(new_val),
            (false, Some(position)) => elements[position] = new_val,
            _ => return false,
        },
        _ => return false,
    }
    true
}

/// The value at `ptr` as its parent's positions and its own position.
fn resolve_parent(root: &MutVal, ptr: &[u8]) -> Option<(Vec<usize>, usize)> {
    let mut positions = mut_ptr_get(root, ptr)?;
    let position = positions.pop()?;
    Some((positions, position))
}

/// `unsafe_yyjson_mut_ptr_replacex`: replaces the value at `ptr`, if there is one.
pub fn mut_ptr_replace(root: &mut MutVal, ptr: &[u8], new_val: MutVal) -> bool {
    let Some((parents, position)) = resolve_parent(root, ptr) else {
        return false;
    };
    match descend(root, &parents) {
        MutVal::Obj(pairs) => {
            let key = pairs[position].0.clone();
            obj_put(pairs, &key, Some(new_val));
        }
        MutVal::Arr(elements) => elements[position] = new_val,
        _ => return false,
    }
    true
}

/// `unsafe_yyjson_mut_ptr_removex`: removes the value at `ptr` (in an object, every pair
/// with its key), if there is one.
pub fn mut_ptr_remove(root: &mut MutVal, ptr: &[u8]) -> bool {
    let Some((parents, position)) = resolve_parent(root, ptr) else {
        return false;
    };
    match descend(root, &parents) {
        MutVal::Obj(pairs) => {
            let key = pairs[position].0.clone();
            obj_put(pairs, &key, None);
        }
        MutVal::Arr(elements) => {
            elements.remove(position);
        }
        _ => return false,
    }
    true
}

/// One token of a pointer: its text (with `~0` / `~1` escapes still in place) and the
/// number of escapes (`ptr_next_token`).
struct Token<'p> {
    text: &'p [u8],
    escapes: usize,
}

impl Token<'_> {
    /// The unescaped length.
    fn len(&self) -> usize {
        self.text.len() - self.escapes
    }

    /// `ptr_token_eq`.
    fn equals(&self, key: &[u8]) -> bool {
        if key.len() != self.len() {
            return false;
        }
        if self.escapes == 0 {
            return key == self.text;
        }
        let mut token = self.text.iter();
        for &k in key {
            let expected = match token.next() {
                Some(b'~') => match token.next() {
                    Some(b'0') => b'~',
                    _ => b'/',
                },
                Some(&c) => c,
                None => return false,
            };
            if k != expected {
                return false;
            }
        }
        true
    }

    /// `ptr_token_to_idx`: an array index (`-` is the position after the end).
    fn index(&self) -> Option<usize> {
        let text = self.text;
        if text.is_empty() || text.len() > 19 || self.escapes != 0 {
            return None;
        }
        if text[0] == b'0' {
            return (text.len() == 1).then_some(0);
        }
        if text[0] == b'-' {
            return (text.len() == 1).then_some(usize::MAX);
        }
        let mut num = 0usize;
        for &c in text {
            let digit = c.wrapping_sub(b'0');
            if digit > 9 {
                return None;
            }
            num = num * 10 + usize::from(digit);
        }
        (num != 0).then_some(num)
    }
}

/// Splits off the token after the `/` at the start of `ptr` (`ptr_next_token`); `None` on
/// a `~` not followed by `0` or `1`.
fn next_token<'p>(ptr: &mut &'p [u8]) -> Option<Token<'p>> {
    let body = &ptr[1..];
    let len = body.iter().position(|&c| c == b'/').unwrap_or(body.len());
    let text = &body[..len];
    let mut escapes = 0;
    let mut i = 0;
    while i < text.len() {
        if text[i] == b'~' {
            if !matches!(text.get(i + 1), Some(b'0' | b'1')) {
                return None;
            }
            escapes += 1;
            i += 1;
        }
        i += 1;
    }
    *ptr = &body[len..];
    Some(Token { text, escapes })
}

/// The value at JSON pointer `ptr` (which starts with `/`) below `val`.
pub fn ptr_get(doc: &Doc<'_>, val: ValId, ptr: &[u8]) -> Option<ValId> {
    let mut rest = ptr;
    let mut val = val;
    loop {
        let token = next_token(&mut rest)?;
        val = match doc.get_type(val) {
            ValType::Obj => doc
                .obj_iter(val)
                .find(|&(key, _)| token.equals(doc.str(key)))
                .map(|(_, value)| value),
            ValType::Arr => {
                let index = token.index()?;
                doc.arr_get(val, index)
            }
            _ => None,
        }?;
        if rest.is_empty() {
            return Some(val);
        }
    }
}
