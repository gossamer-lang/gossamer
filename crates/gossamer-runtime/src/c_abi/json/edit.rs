//! `json::set`, which returns an object with one member set.
//!
//! The borrowing entry leaves its argument as it was. The `_take` entry
//! consumes the argument's handle, so an object nothing else reads is changed
//! where it lies.

use std::sync::{Arc, LazyLock, OnceLock};

use gossamer_core::json::TapeKind;

use super::*;

/// The tree a handle reads while its value is out being updated.
static PLACEHOLDER: LazyLock<Arc<JsonTree>> =
    LazyLock::new(|| Arc::new(JsonTree::Value(serde_json::Value::Null)));

impl GosJson {
    /// A handle onto `null` that shares one tree with every other placeholder.
    fn placeholder() -> GosJson {
        GosJson {
            tree: Arc::clone(&PLACEHOLDER),
            view: SyncRawPtr::NULL,
            node: 0,
            owners: one_owner(),
        }
    }

    /// A handle onto `node` as the root of a tree.
    fn of_node(node: JsonNode) -> GosJson {
        GosJson {
            tree: Arc::new(JsonTree::Built(BuiltNode {
                node,
                tree: OnceLock::new(),
            })),
            view: SyncRawPtr::NULL,
            node: 0,
            owners: one_owner(),
        }
    }

    /// A handle onto node `node` of the parsed document this handle reads.
    fn at_tape(&self, node: u32) -> GosJson {
        GosJson {
            tree: Arc::clone(&self.tree),
            view: SyncRawPtr::NULL,
            node,
            owners: one_owner(),
        }
    }

    /// A handle onto `child`, a value inside the tree this handle reads.
    fn at_value(&self, child: &serde_json::Value) -> GosJson {
        GosJson {
            tree: Arc::clone(&self.tree),
            view: SyncRawPtr::new(std::ptr::from_ref(child).cast_mut()),
            node: 0,
            owners: one_owner(),
        }
    }

    /// Whether this handle reads an object.
    fn is_object(&self) -> bool {
        match self.built() {
            Some(node) => matches!(node, JsonNode::Object(_)),
            None => match self.json_ref() {
                JsonRef::Tape(doc, index) => doc.node(index).kind() == TapeKind::Object,
                JsonRef::Value(value) => value.is_object(),
            },
        }
    }

    /// The elements of the array or the members of the object this handle
    /// reads, as a node the caller owns. A built node only this handle reads
    /// is taken as it is; any other is copied one level, its children read
    /// where they lie. `Err(self)` for a value that is neither.
    fn into_node(self) -> Result<JsonNode, GosJson> {
        if self.view.is_null() && matches!(&*self.tree, JsonTree::Built(_)) {
            let GosJson {
                tree, view, node, ..
            } = self;
            return match Arc::try_unwrap(tree) {
                Ok(JsonTree::Built(built)) => Ok(built.node),
                Ok(other) => Err(GosJson {
                    tree: Arc::new(other),
                    view,
                    node,
                    owners: one_owner(),
                }),
                Err(shared) => match &*shared {
                    JsonTree::Built(built) => Ok(built.node.share()),
                    _ => Err(GosJson {
                        tree: shared,
                        view,
                        node,
                        owners: one_owner(),
                    }),
                },
            };
        }
        let opened = match self.json_ref() {
            JsonRef::Tape(doc, index) => match doc.node(index).kind() {
                TapeKind::Array => Some(JsonNode::Array(
                    doc.children(index).map(|at| self.at_tape(at)).collect(),
                )),
                TapeKind::Object => Some(JsonNode::Object(
                    doc.members(index)
                        .iter()
                        .map(|&key| (JsonKey::Parsed(self.at_tape(key)), self.at_tape(key + 1)))
                        .collect(),
                )),
                _ => None,
            },
            JsonRef::Value(serde_json::Value::Array(items)) => Some(JsonNode::Array(
                items.iter().map(|item| self.at_value(item)).collect(),
            )),
            JsonRef::Value(serde_json::Value::Object(members)) => Some(JsonNode::object(
                members
                    .iter()
                    .map(|(name, value)| (name.clone(), self.at_value(value)))
                    .collect(),
            )),
            JsonRef::Value(_) => None,
        };
        opened.ok_or(self)
    }
}

/// `value` with `change` applied to its members, or `value` as it is when it
/// is not an object.
fn with_members(value: GosJson, change: impl FnOnce(&mut Vec<(JsonKey, GosJson)>)) -> GosJson {
    if !value.is_object() {
        return value;
    }
    match value.into_node() {
        Ok(JsonNode::Object(mut members)) => {
            change(&mut members);
            GosJson::of_node(JsonNode::Object(members))
        }
        Ok(node) => GosJson::of_node(node),
        Err(value) => value,
    }
}

fn with_member(value: GosJson, key: String, item: GosJson) -> GosJson {
    with_members(value, |members| {
        match members.binary_search_by(|(name, _)| name.text().as_ref().cmp(key.as_str())) {
            Ok(at) => members[at].1 = item,
            Err(at) => members.insert(at, (JsonKey::Owned(key), item)),
        }
    })
}

/// Runs `update` on the value the handle `j` holds and stores the result in the
/// same handle, which is returned.
///
/// # Safety `j` is null or a live handle the caller gives up.
unsafe fn update_taken(j: *mut GosJson, update: impl FnOnce(GosJson) -> GosJson) -> *mut GosJson {
    if j.is_null() || crate::c_abi::rc::in_region_arena(j.cast()) {
        // A region drops its handle at pop, so the result is a new handle. SAFETY:
        // `j` is null or a live handle (the caller's contract).
        return json_box(update(unsafe { share_json_handle(j) }));
    }
    // SAFETY: `j` is non-null and outside a region (checked above).
    if unsafe { json_has_other_owners(j) } {
        // SAFETY: `j` is a live handle whose reference the caller gives up.
        return json_box(update(unsafe { take_json_handle(j) }));
    }
    // SAFETY: `j` is non-null and outside a region (checked above), a live handle the caller
    // gives up, so nothing else reads it during the call.
    let slot = unsafe { &mut *j };
    let value = std::mem::replace(slot, GosJson::placeholder());
    *slot = update(value);
    j
}

/// The member name a key argument spells.
///
/// # Safety
/// `key` is null or a live string argument of compiled code.
unsafe fn key_text(key: *const c_char) -> String {
    if key.is_null() {
        String::new()
    } else {
        // SAFETY: `key` is non-null (checked above) and live for the call (the caller's
        // contract).
        unsafe { crate::c_abi::gos_str_arg_string(key) }
    }
}

/// `json::set(object, key, value)`: the object with member `key` set to
/// `value`, added when the object has no such member. Any other value is
/// returned as it is.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_set(
    j: *const GosJson,
    key: *const c_char,
    value: *const GosJson,
) -> *mut GosJson {
    ffi_entry!({
        // SAFETY: the arguments are live for the call or null (C-ABI contract), which
        // `share_json_handle` and `key_text` accept.
        unsafe {
            json_box(with_member(
                share_json_handle(j),
                key_text(key),
                share_json_handle(value),
            ))
        }
    })
}

/// [`gos_rt_json_set`] over a handle the caller gives up.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_set_take(
    j: *mut GosJson,
    key: *const c_char,
    value: *const GosJson,
) -> *mut GosJson {
    ffi_entry!({
        // SAFETY: `j` is a handle the caller gives up; `key` and `value` are live for the call
        // or null (C-ABI contract).
        unsafe {
            let (key, value) = (key_text(key), share_json_handle(value));
            update_taken(j, |object| with_member(object, key, value))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(text: &str) -> GosJson {
        let (text, tape) = gossamer_core::json::parse_to_tape(
            text.as_bytes(),
            gossamer_core::json::DuplicateKeys::UseLast,
        )
        .expect("test document parses");
        // SAFETY: `GosJson::parsed` returns a new box this test owns.
        unsafe { take_json_handle(GosJson::parsed(text, tape)) }
    }

    fn text(value: &GosJson) -> String {
        String::from_utf8(render_json_bytes(value, false)).expect("rendered JSON is UTF-8")
    }

    #[test]
    fn set_keeps_members_in_key_order() {
        let doc = parsed(r#"{"b":2,"d":4,"a":1}"#);
        assert_eq!(
            text(&with_member(doc.share(), "c".to_string(), parsed("3"))),
            r#"{"a":1,"b":2,"c":3,"d":4}"#
        );
        assert_eq!(
            text(&with_member(doc.share(), "b".to_string(), parsed("[]"))),
            r#"{"a":1,"b":[],"d":4}"#
        );
        assert_eq!(text(&doc), r#"{"a":1,"b":2,"d":4}"#);
    }

    #[test]
    fn set_on_a_value_that_is_no_object_answers_it_as_it_is() {
        for source in ["null", "true", "7", r#""text""#, "[1]"] {
            assert_eq!(
                text(&with_member(parsed(source), "a".to_string(), parsed("1"))),
                source
            );
        }
    }

    #[test]
    fn a_taken_handle_holds_the_result() {
        let handle = json_box(parsed(r#"{"a":1}"#));
        let key = c"b";
        let value = json_box(parsed("2"));
        // SAFETY: `handle` and `value` are fresh boxes this test owns; the call consumes
        // `handle` and returns it.
        unsafe {
            let result = gos_rt_json_set_take(handle, key.as_ptr(), value);
            assert_eq!(result, handle);
            assert_eq!(text(&*result), r#"{"a":1,"b":2}"#);
            gos_rt_json_free(result);
            gos_rt_json_free(value);
        }
    }

    #[test]
    fn integers_render_with_their_own_digits() {
        for source in [
            "0",
            "7",
            "-7",
            "10",
            "-10",
            "9223372036854775807",
            "-9223372036854775808",
            "18446744073709551615",
            "[1,-2,300,-4000]",
        ] {
            assert_eq!(text(&parsed(source)), source);
        }
    }
}
