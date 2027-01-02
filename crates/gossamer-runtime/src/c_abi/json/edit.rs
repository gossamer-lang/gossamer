//! `json::set`, which returns an object with one member set.
//!
//! The borrowing entry leaves its argument as it was. The `_take` entry
//! consumes the argument's handle, so an object nothing else reads is changed
//! where it lies.

use super::*;

impl JsonPlace {
    /// A value of its own at `child`, a value inside the tree this reads.
    fn at_value(&self, child: &serde_json::Value) -> JsonPlace {
        JsonPlace {
            tree: self.tree.clone(),
            view: SyncRawPtr::new(std::ptr::from_ref(child).cast_mut()),
            node: 0,
        }
    }

    /// The members of the object this reads, to set some of them. `None` for a
    /// value that is not an object.
    fn open_object(&self) -> Option<Members> {
        match self.built() {
            Some(JsonNode::Object(members)) => return Some(members.share()),
            Some(JsonNode::Array(_)) => return None,
            None => {}
        }
        if let JsonRef::Value(value) = self.json_ref() {
            let members = value.as_object()?;
            return Some(Members::Listed(
                members
                    .iter()
                    .map(|(name, value)| (name.clone(), self.at_value(value)))
                    .collect(),
            ));
        }
        node::Changed::of(&self.tree, self.node).map(Members::Changed)
    }
}

/// `value` with member `key` set to `item`, or `value` as it is when it is
/// not an object. An object only `value` reads is changed where it lies.
fn with_member(mut value: JsonPlace, key: &str, item: JsonPlace) -> JsonPlace {
    if value.view.is_null()
        && let Some(JsonTree::Built(built)) = value.tree.get_mut()
        && let JsonNode::Object(members) = &mut built.node
    {
        members.set(key, item);
        // The tree read before the change no longer describes the node.
        built.tree = OnceTree::new();
        return value;
    }
    let Some(mut members) = value.open_object() else {
        return value;
    };
    members.set(key, item);
    JsonPlace::of_node(JsonNode::Object(members))
}

/// The member name a key argument spells, with bytes that are not UTF-8
/// replaced.
///
/// # Safety
/// `key` is null or a string argument of compiled code, live for `'a`.
unsafe fn key_text<'a>(key: *const c_char) -> Cow<'a, str> {
    if key.is_null() {
        return Cow::Borrowed("");
    }
    // SAFETY: `key` is non-null (checked above) and live (the caller's contract).
    unsafe { crate::c_abi::gos_str_arg_lossy(key) }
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
                &key_text(key),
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
            json_box(with_member(
                take_json_handle(j),
                &key_text(key),
                share_json_handle(value),
            ))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(text: &str) -> JsonPlace {
        let (text, tape) = gossamer_core::json::parse_to_tape(
            text.as_bytes(),
            gossamer_core::json::DuplicateKeys::UseLast,
        )
        .expect("test document parses");
        // SAFETY: `GosJson::parsed` returns a new box this test owns.
        unsafe { take_json_handle(JsonPlace::parsed(text, tape)) }
    }

    fn text(value: &JsonPlace) -> String {
        String::from_utf8(render_json_bytes(value, false)).expect("rendered JSON is UTF-8")
    }

    #[test]
    fn set_keeps_members_in_key_order() {
        let doc = parsed(r#"{"b":2,"d":4,"a":1}"#);
        assert_eq!(
            text(&with_member(doc.share(), "c", parsed("3"))),
            r#"{"a":1,"b":2,"c":3,"d":4}"#
        );
        assert_eq!(
            text(&with_member(doc.share(), "b", parsed("[]"))),
            r#"{"a":1,"b":[],"d":4}"#
        );
        assert_eq!(text(&doc), r#"{"a":1,"b":2,"d":4}"#);
    }

    #[test]
    fn members_set_in_any_order_land_where_their_keys_sort() {
        let source = r#"{"a":0,"c":0,"e":0,"g":0,"i":0,"k":0,"m":0}"#;
        for order in [
            ["a", "b", "g", "m", "n", "c"],
            ["n", "m", "g", "c", "b", "a"],
            ["g", "a", "n", "b", "m", "c"],
        ] {
            let mut doc = parsed(source);
            let mut expected: serde_json::Value = serde_json::from_str(source).expect("JSON");
            for (at, key) in order.into_iter().enumerate() {
                doc = with_member(doc, key, parsed(&at.to_string()));
                expected[key] = at.into();
                // Reading the tree between changes must not freeze it.
                assert_eq!(doc.json_ref().to_value(), expected);
            }
            assert_eq!(text(&doc), expected.to_string());
        }
    }

    #[test]
    fn set_leaves_another_holder_of_the_object_as_it_was() {
        let first = with_member(parsed(r#"{"a":1}"#), "b", parsed("2"));
        let second = with_member(first.share(), "b", parsed("3"));
        assert_eq!(text(&first), r#"{"a":1,"b":2}"#);
        assert_eq!(text(&second), r#"{"a":1,"b":3}"#);
    }

    #[test]
    fn a_changed_object_reads_like_one_built_that_way() {
        // Escaped keys, and a repeated one, whose last value counts.
        let source = r#"{"\u0062":1,"a\"q":[1],"z":{"k":2},"z":{"k":3}}"#;
        let doc = with_member(parsed(source), "a\"q", parsed("true"));
        let doc = with_member(doc, "c", parsed(r#""new""#));
        let doc = with_member(doc, "a", parsed("0"));
        let doc = with_member(doc, "zz", parsed("null"));
        let doc = with_member(doc, "c", parsed("9"));
        let rendered = r#"{"a":0,"a\"q":true,"b":1,"c":9,"z":{"k":3},"zz":null}"#;
        assert_eq!(text(&doc), rendered);
        let node = doc.built().expect("a built object");
        assert_eq!(node.len(), 6);
        for (key, value) in [("a", "0"), ("b", "1"), ("c", "9"), ("z", r#"{"k":3}"#)] {
            assert_eq!(text(&node.member(key).expect("a member")), value);
        }
        assert!(node.member("d").is_none());
        let expected: serde_json::Value = serde_json::from_str(rendered).expect("JSON");
        assert_eq!(doc.json_ref().to_value(), expected);
    }

    #[test]
    fn set_on_a_value_that_is_no_object_answers_it_as_it_is() {
        for source in ["null", "true", "7", r#""text""#, "[1]"] {
            assert_eq!(text(&with_member(parsed(source), "a", parsed("1"))), source);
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
            assert_eq!(
                text(&json_handle(result).expect("a value")),
                r#"{"a":1,"b":2}"#
            );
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
