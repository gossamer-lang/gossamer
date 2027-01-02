//! Arrays and objects a program built or changed.
//!
//! A node names its children where they already lie, so building one costs
//! what was built and not what it holds: a reordered array is a list of
//! handles, and a parsed object with a member set is that object and the
//! member.

use super::handle::{GosJson, HandleWords, JsonPlace, TreeRef, json_box};
use super::{JsonRef, JsonTree, OnceTree, ParsedTape, SyncRawPtr, TapeKind};

/// An array or object built from other values.
pub(super) enum JsonNode {
    Array(Items),
    Object(Members),
}

/// The elements of a built array.
pub(super) enum Items {
    /// Handles that each fit a word.
    Words(HandleWords),
    Places(Vec<JsonPlace>),
}

/// The members of a built object, one per key.
pub(super) enum Members {
    /// In key order.
    Listed(Vec<(String, JsonPlace)>),
    Changed(Changed),
}

/// A parsed object with some members set.
pub(super) struct Changed {
    /// The parsed document.
    tree: TreeRef,
    /// The object's node.
    object: u32,
    /// New values of members the object has, by the member's place in key
    /// order, ascending.
    replaced: Vec<(u32, JsonPlace)>,
    /// Members the object does not have, in key order.
    added: Vec<(String, JsonPlace)>,
}

/// A built node, and the tree it reads as for a read that wants one. The tree
/// is made the first time such a read happens. Walking the node's children,
/// counting them, and rendering it never need it.
pub(super) struct BuiltNode {
    pub(super) node: JsonNode,
    pub(super) tree: OnceTree,
}

impl BuiltNode {
    pub(super) fn new(node: JsonNode) -> Self {
        Self {
            node,
            tree: OnceTree::new(),
        }
    }
}

/// The name of a member.
#[derive(Clone, Copy)]
pub(super) enum Name<'a> {
    /// A key string of a parsed document.
    Node(&'a ParsedTape, u32),
    Text(&'a str),
}

/// A child, read where it lies.
#[derive(Clone, Copy)]
pub(super) enum Lying<'a> {
    Node(&'a TreeRef, u32),
    Place(&'a JsonPlace),
}

impl Name<'_> {
    /// Hands the name's text, escapes resolved, to `read`.
    #[inline]
    pub(super) fn with_text<R>(self, read: impl FnOnce(&[u8]) -> R) -> R {
        match self {
            Self::Text(text) => read(text.as_bytes()),
            Self::Node(doc, node) => match doc.plain_bytes(node) {
                Some(bytes) => read(bytes),
                None => read(doc.string(node).as_bytes()),
            },
        }
    }

    pub(super) fn to_text(self) -> String {
        self.with_text(|bytes| String::from_utf8_lossy(bytes).into_owned())
    }
}

impl Lying<'_> {
    /// A value of its own there.
    pub(super) fn place(self) -> JsonPlace {
        match self {
            Self::Node(tree, node) => JsonPlace::at(tree.clone(), node),
            Self::Place(place) => place.share(),
        }
    }

    /// A handle of its own onto it.
    pub(super) fn handle(self) -> *mut GosJson {
        json_box(self.place())
    }

    fn to_value(self) -> serde_json::Value {
        match self {
            Self::Node(tree, node) => match &**tree {
                JsonTree::Tape(doc) => JsonRef::Tape(doc, node).to_value(),
                _ => serde_json::Value::Null,
            },
            Self::Place(place) => place.json_ref().to_value(),
        }
    }
}

impl JsonNode {
    /// An object of `pairs`, the last of a repeated key kept, as inserting
    /// them into a map in turn leaves it.
    pub(super) fn object(mut pairs: Vec<(String, JsonPlace)>) -> Self {
        // A stable sort keeps equal keys in the order they were given.
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        let mut members: Vec<(String, JsonPlace)> = Vec::with_capacity(pairs.len());
        for (name, value) in pairs {
            match members.last_mut() {
                Some(last) if last.0 == name => last.1 = value,
                _ => members.push((name, value)),
            }
        }
        Self::Object(Members::Listed(members))
    }

    /// The member `key` of an object, as a value of its own.
    pub(super) fn member(&self, key: &str) -> Option<JsonPlace> {
        match self {
            Self::Object(members) => members.get(key),
            Self::Array(_) => None,
        }
    }

    /// Element `index` of an array, as a value of its own.
    pub(super) fn element(&self, index: usize) -> Option<JsonPlace> {
        match self {
            Self::Array(Items::Words(words)) => words.place(index),
            Self::Array(Items::Places(places)) => places.get(index).map(JsonPlace::share),
            Self::Object(_) => None,
        }
    }

    pub(super) fn len(&self) -> usize {
        match self {
            Self::Array(items) => items.len(),
            Self::Object(members) => members.len(),
        }
    }

    /// The length of a document the node's children lie in, 0 for none found.
    pub(super) fn document_len(&self) -> usize {
        match self {
            Self::Array(Items::Words(words)) => words.document_len(),
            Self::Object(Members::Changed(changed)) => changed.doc().span(0).len(),
            _ => 0,
        }
    }

    /// The node as a tree of its own.
    pub(super) fn to_value(&self) -> serde_json::Value {
        match self {
            Self::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                items.each(|item| out.push(item.json_ref().to_value()));
                serde_json::Value::Array(out)
            }
            Self::Object(members) => {
                let mut out = serde_json::Map::new();
                members.each(|name, value| {
                    out.insert(name.to_text(), value.to_value());
                });
                serde_json::Value::Object(out)
            }
        }
    }
}

impl Items {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Words(words) => words.len(),
            Self::Places(places) => places.len(),
        }
    }

    /// Calls `visit` with each element in order.
    #[inline]
    pub(super) fn each(&self, mut visit: impl FnMut(&JsonPlace)) {
        match self {
            Self::Words(words) => words.each(visit),
            Self::Places(places) => places.iter().for_each(&mut visit),
        }
    }
}

impl Members {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Listed(members) => members.len(),
            Self::Changed(changed) => {
                changed.doc().member_count(changed.object) + changed.added.len()
            }
        }
    }

    fn get(&self, key: &str) -> Option<JsonPlace> {
        match self {
            Self::Listed(members) => find(members, key).ok().map(|at| members[at].1.share()),
            Self::Changed(changed) => changed.get(key),
        }
    }

    /// Calls `visit` with each member in key order.
    #[inline]
    pub(super) fn each(&self, mut visit: impl FnMut(Name<'_>, Lying<'_>)) {
        match self {
            Self::Listed(members) => {
                for (name, value) in members {
                    visit(Name::Text(name), Lying::Place(value));
                }
            }
            Self::Changed(changed) => changed.each(visit),
        }
    }

    /// Sets the member `key` to `item`.
    pub(super) fn set(&mut self, key: &str, item: JsonPlace) {
        match self {
            Self::Listed(members) => put(members, key, item),
            Self::Changed(changed) => changed.set(key, item),
        }
    }

    /// The same members as an object of its own.
    pub(super) fn share(&self) -> Self {
        let listed = |members: &[(String, JsonPlace)]| {
            members
                .iter()
                .map(|(name, value)| (name.clone(), value.share()))
                .collect()
        };
        match self {
            Self::Listed(members) => Self::Listed(listed(members)),
            Self::Changed(changed) => Self::Changed(Changed {
                tree: changed.tree.clone(),
                object: changed.object,
                replaced: changed
                    .replaced
                    .iter()
                    .map(|(place, value)| (*place, value.share()))
                    .collect(),
                added: listed(&changed.added),
            }),
        }
    }
}

/// The place of `key` in `members`, or where it belongs.
fn find(members: &[(String, JsonPlace)], key: &str) -> Result<usize, usize> {
    members.binary_search_by(|(name, _)| name.as_str().cmp(key))
}

fn put(members: &mut Vec<(String, JsonPlace)>, key: &str, item: JsonPlace) {
    match find(members, key) {
        Ok(at) => members[at].1 = item,
        Err(at) => members.insert(at, (key.to_string(), item)),
    }
}

/// Whether the key string at `node` of `doc` reads `key`.
#[inline]
fn key_is(doc: &ParsedTape, node: u32, key: &str) -> bool {
    match doc.plain_bytes(node) {
        Some(name) => name == key.as_bytes(),
        None => doc.string(node) == key,
    }
}

/// How the key string at `node` of `doc` orders against `key`.
#[inline]
fn key_order(doc: &ParsedTape, node: u32, key: &str) -> std::cmp::Ordering {
    match doc.plain_bytes(node) {
        // UTF-8 orders as its bytes do.
        Some(name) => name.cmp(key.as_bytes()),
        None => doc.string(node).as_ref().cmp(key),
    }
}

impl Changed {
    /// The object at `object` of the parsed document `tree`, with nothing set.
    /// `None` when that is no parsed object.
    pub(super) fn of(tree: &TreeRef, object: u32) -> Option<Self> {
        let JsonTree::Tape(doc) = &**tree else {
            return None;
        };
        (doc.node(object).kind() == TapeKind::Object).then(|| Self {
            tree: tree.clone(),
            object,
            replaced: Vec::new(),
            added: Vec::new(),
        })
    }

    fn doc(&self) -> &ParsedTape {
        match &*self.tree {
            JsonTree::Tape(doc) => doc,
            _ => unreachable!("`of` takes a parsed document"),
        }
    }

    /// The place of `key` among the parsed object's members in key order.
    fn place_of(&self, key: &str) -> Option<u32> {
        /// How many members after the last one set are tried before the whole
        /// object is searched: a walk of an object sets members in key order.
        const NEAR: usize = 4;
        let doc = self.doc();
        let members = doc.sorted_members(self.object);
        let from = self
            .replaced
            .last()
            .map_or(0, |(place, _)| *place as usize + 1);
        let near = members.iter().enumerate().skip(from).take(NEAR);
        let place = near
            .into_iter()
            .find(|&(_, &node)| key_is(doc, node, key))
            .map(|(at, _)| at)
            .or_else(|| {
                members
                    .binary_search_by(|&node| key_order(doc, node, key))
                    .ok()
            })?;
        u32::try_from(place).ok()
    }

    fn get(&self, key: &str) -> Option<JsonPlace> {
        if let Some(place) = self.place_of(key) {
            let set = self.replaced.binary_search_by_key(&place, |(at, _)| *at);
            return Some(if let Ok(at) = set {
                self.replaced[at].1.share()
            } else {
                let key = self.doc().sorted_members(self.object)[place as usize];
                JsonPlace::at(self.tree.clone(), key + 1)
            });
        }
        let at = find(&self.added, key).ok()?;
        Some(self.added[at].1.share())
    }

    fn set(&mut self, key: &str, item: JsonPlace) {
        let Some(place) = self.place_of(key) else {
            put(&mut self.added, key, item);
            return;
        };
        match self.replaced.binary_search_by_key(&place, |(at, _)| *at) {
            Ok(at) => self.replaced[at].1 = item,
            Err(at) => self.replaced.insert(at, (place, item)),
        }
    }

    #[inline]
    fn each(&self, mut visit: impl FnMut(Name<'_>, Lying<'_>)) {
        let doc = self.doc();
        let mut replaced = self.replaced.iter().peekable();
        let mut added = self.added.iter().peekable();
        for (place, &key) in doc.sorted_members(self.object).iter().enumerate() {
            while let Some((name, value)) =
                added.next_if(|(name, _)| key_order(doc, key, name).is_gt())
            {
                visit(Name::Text(name), Lying::Place(value));
            }
            match replaced.next_if(|(at, _)| *at as usize == place) {
                Some((_, value)) => visit(Name::Node(doc, key), Lying::Place(value)),
                None => visit(Name::Node(doc, key), Lying::Node(&self.tree, key + 1)),
            }
        }
        for (name, value) in added {
            visit(Name::Text(name), Lying::Place(value));
        }
    }
}

impl JsonPlace {
    /// Node `node` of the parsed document `tree`, or the whole of any other.
    pub(super) fn at(tree: TreeRef, node: u32) -> Self {
        Self {
            tree,
            view: SyncRawPtr::NULL,
            node,
        }
    }

    /// A value reading `node` as the root of a tree.
    pub(super) fn of_node(node: JsonNode) -> Self {
        Self::at(TreeRef::new(JsonTree::Built(BuiltNode::new(node))), 0)
    }
}
