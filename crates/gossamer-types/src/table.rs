//! Side-table mapping AST nodes to the types assigned by the checker.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};

use gossamer_ast::NodeId;

use crate::ty::Ty;

/// Persistent `NodeId → Ty` map produced by the type checker.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct TypeTable {
    #[serde(serialize_with = "gossamer_ast::ordered::map")]
    entries: HashMap<NodeId, Ty>,
    #[serde(serialize_with = "gossamer_ast::ordered::map")]
    method_owners: HashMap<NodeId, String>,
    #[serde(default, serialize_with = "gossamer_ast::ordered::map")]
    method_traits: HashMap<NodeId, String>,
    #[serde(serialize_with = "gossamer_ast::ordered::map")]
    operator_methods: HashMap<NodeId, String>,
    /// The const arguments an operator's method takes, by the node of the
    /// operand the operator is implemented for.
    #[serde(default, serialize_with = "gossamer_ast::ordered::map")]
    operator_const_args: HashMap<NodeId, Vec<ConstGenericArg>>,
    #[serde(serialize_with = "gossamer_ast::ordered::map")]
    const_generic_args: HashMap<NodeId, Vec<ConstGenericArg>>,
    #[serde(default, serialize_with = "gossamer_ast::ordered::map")]
    method_const_params: HashMap<NodeId, Vec<MethodConstParam>>,
    #[serde(serialize_with = "gossamer_ast::ordered::set")]
    receiver_writes: HashSet<NodeId>,
}

/// A const parameter of an `impl` block that one of its methods reads.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MethodConstParam {
    /// The parameter's name.
    pub name: String,
    /// The parameter's declared type.
    pub ty: Ty,
    /// The array `self` holds whose length the parameter is. `None` for a
    /// parameter the method's callers pass instead.
    pub length_of: Option<LengthOf>,
}

/// An array a struct holds, by where its length is read.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LengthOf {
    /// The struct's field.
    pub field: String,
    /// The field's type.
    pub ty: Ty,
    /// How many arrays the field nests around the one measured.
    pub depth: u32,
}

/// The value a call hands one const generic parameter of its callee.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ConstGenericArg {
    /// A value known where the call is written.
    Value {
        /// The value.
        value: i128,
        /// The parameter's declared type.
        ty: Ty,
    },
    /// The caller's own const generic parameter, forwarded by name.
    Param {
        /// The caller's parameter name.
        name: String,
        /// The parameter's declared type.
        ty: Ty,
    },
}

impl TypeTable {
    /// Returns an empty table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the type assigned to `node`.
    pub fn insert(&mut self, node: NodeId, ty: Ty) {
        self.entries.insert(node, ty);
    }

    /// Returns the type recorded for `node`, if any.
    #[must_use]
    pub fn get(&self, node: NodeId) -> Option<Ty> {
        self.entries.get(&node).copied()
    }

    /// Records the `impl` block a method call resolves to, named by the type
    /// the block was written for.
    ///
    /// The receiver's type decides which block a call reaches, and it is known
    /// here and nowhere later: a container and a structural type both reach a
    /// method as an untyped handle, which the lowering below types the way it
    /// types an integer. Resolving here is what lets two types implement one
    /// trait and each call reach its own body.
    pub fn insert_method_owner(&mut self, node: NodeId, owner: String) {
        self.method_owners.insert(node, owner);
    }

    /// Records the trait a method call on a type-parameter receiver reaches
    /// its method through, the bound that declares it. Such a receiver names
    /// no `impl` block, and the trait's declaration is what says how the
    /// method takes `self`.
    pub fn insert_method_trait(&mut self, node: NodeId, trait_name: String) {
        self.method_traits.insert(node, trait_name);
    }

    /// Records that the method call whose receiver is `receiver` writes it:
    /// the method it resolves to takes `&mut self`, or is a built-in method
    /// that writes its receiver.
    pub fn insert_receiver_write(&mut self, receiver: NodeId) {
        self.receiver_writes.insert(receiver);
    }

    /// Whether the method call whose receiver is `receiver` writes it.
    #[must_use]
    pub fn writes_receiver(&self, receiver: NodeId) -> bool {
        self.receiver_writes.contains(&receiver)
    }

    /// Records the const arguments the operator applied to `operand` passes.
    pub fn insert_operator_const_args(&mut self, operand: NodeId, args: Vec<ConstGenericArg>) {
        self.operator_const_args.insert(operand, args);
    }

    /// The const arguments the operator applied to `operand` passes.
    #[must_use]
    pub fn operator_const_args(&self, operand: NodeId) -> &[ConstGenericArg] {
        self.operator_const_args
            .get(&operand)
            .map_or(&[], Vec::as_slice)
    }

    /// Records the method an operator reaches when its type implements the
    /// operator for more than one right-hand type, keyed by the left operand
    /// (or the assigned place of a compound assignment).
    pub fn insert_operator_method(&mut self, operand: NodeId, method: String) {
        self.operator_methods.insert(operand, method);
    }

    /// The method recorded for the operator whose left operand is `operand`.
    #[must_use]
    pub fn operator_method(&self, operand: NodeId) -> Option<&str> {
        self.operator_methods.get(&operand).map(String::as_str)
    }

    /// The `impl` owner recorded for a method call, if one was.
    #[must_use]
    pub fn method_owner(&self, node: NodeId) -> Option<&str> {
        self.method_owners.get(&node).map(String::as_str)
    }

    /// The bound trait recorded for a method call on a type-parameter
    /// receiver, if one was.
    #[must_use]
    pub fn method_trait(&self, node: NodeId) -> Option<&str> {
        self.method_traits.get(&node).map(String::as_str)
    }

    /// Records the const parameters of its `impl` block the method with the
    /// body `body` reads.
    pub fn insert_method_const_params(&mut self, body: NodeId, params: Vec<MethodConstParam>) {
        self.method_const_params.insert(body, params);
    }

    /// The parameters [`Self::insert_method_const_params`] recorded for `body`.
    #[must_use]
    pub fn method_const_params(&self, body: NodeId) -> &[MethodConstParam] {
        self.method_const_params
            .get(&body)
            .map_or(&[], Vec::as_slice)
    }

    /// Records the const generic arguments a call hands its callee, in the
    /// order the callee declares its const parameters.
    pub fn insert_const_generic_args(&mut self, callee: NodeId, args: Vec<ConstGenericArg>) {
        self.const_generic_args.insert(callee, args);
    }

    /// The const generic arguments recorded for the call whose callee is
    /// `callee`, if it has any.
    #[must_use]
    pub fn const_generic_args(&self, callee: NodeId) -> Option<&[ConstGenericArg]> {
        self.const_generic_args.get(&callee).map(Vec::as_slice)
    }

    /// Returns every `(NodeId, Ty)` pair in ascending node order.
    #[must_use]
    pub fn sorted_entries(&self) -> Vec<(NodeId, Ty)> {
        let mut pairs: Vec<(NodeId, Ty)> = self.entries.iter().map(|(k, v)| (*k, *v)).collect();
        pairs.sort_by_key(|(node, _)| node.as_u32());
        pairs
    }

    /// Returns the number of annotated nodes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no types have been recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
