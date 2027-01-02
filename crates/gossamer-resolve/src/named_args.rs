//! Rewrites labelled and defaulted call arguments into positional order.
//!
//! `f(width: 10)` and `fn f(width: i64 = 10)` are caller-side spellings
//! only. This pass runs between resolution and type checking, turns every
//! call into the plain positional form its callee declares, and empties
//! [`SourceFile::named_args`]. Nothing after it - the checker, HIR, MIR,
//! any tier's codegen - can tell a labelled call from a positional one,
//! so the calling convention is untouched and no tier needs to agree
//! about anything new.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};

use gossamer_ast::visitor::{VisitorMut, walk_expr_mut, walk_item_mut};
use gossamer_ast::{
    ArrayExpr, Expr, ExprKind, FnDecl, FnParam, ImplItem, Item, ItemKind, Literal, ModBody, NodeId,
    NodeIdGenerator, PathExpr, PathSegment, SourceFile, TraitItem, Type, TypeKind,
};
use gossamer_lex::Span;

use crate::diagnostic::{ResolveDiagnostic, ResolveError};
use crate::resolutions::{Resolution, Resolutions};
use crate::scope::PRELUDE_SENTINEL;
use crate::{DefId, DefKind};

/// One callee's parameters, in declared order.
#[derive(Debug, Clone, Default, PartialEq)]
struct Signature {
    /// Parameter names, excluding any `self` receiver.
    names: Vec<String>,
    /// Constant default for each parameter, positionally.
    defaults: Vec<Option<Expr>>,
    /// What each default denotes, so declarations compare by value.
    default_keys: Vec<Option<String>>,
}

impl Signature {
    fn has_defaults(&self) -> bool {
        self.defaults.iter().any(Option::is_some)
    }

    /// Two declarations rewrite a call identically when they agree on
    /// parameter names and on the value of every default.
    fn rewrites_same_as(&self, other: &Self) -> bool {
        self.names == other.names && self.default_keys == other.default_keys
    }
}

/// What a constant default denotes, for comparing two declarations without
/// comparing their node ids: literals by value and names by the definition
/// they resolve to. A form with no such key is keyed by its own node, so
/// two declarations never compare equal through it.
fn default_key(expr: &Expr, resolutions: &Resolutions) -> String {
    let keys = |exprs: &[Expr]| {
        exprs
            .iter()
            .map(|e| default_key(e, resolutions))
            .collect::<Vec<_>>()
            .join(",")
    };
    let array = |arr: &ArrayExpr| match arr {
        ArrayExpr::List(elems) => keys(elems),
        ArrayExpr::Repeat { value, count } => format!(
            "{};{}",
            default_key(value, resolutions),
            default_key(count, resolutions)
        ),
    };
    match &expr.kind {
        ExprKind::Literal(lit) => format!("{lit:?}"),
        ExprKind::Unary { op, operand } => format!("{op:?}{}", default_key(operand, resolutions)),
        // A qualified path resolves to the type at its head, so the member
        // it names is part of what it denotes.
        ExprKind::Path(path) => match target_def(expr.id, resolutions) {
            Some(def) if path.segments.len() > 1 => {
                format!("{def:?}::{}", describe_path(path))
            }
            Some(def) => format!("{def:?}"),
            None => format!("{}@{:?}", describe_path(path), resolutions.get(expr.id)),
        },
        ExprKind::Call { callee, args } => {
            format!("{}({})", default_key(callee, resolutions), keys(args))
        }
        ExprKind::Struct {
            path,
            fields,
            base: None,
            ..
        } => {
            let fields = fields
                .iter()
                .map(|field| {
                    let value = field
                        .value
                        .as_ref()
                        .map(|v| default_key(v, resolutions))
                        .unwrap_or_default();
                    format!("{}:{value}", field.name.name)
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{}{{{fields}}}", describe_path(path))
        }
        ExprKind::Tuple(elems) => format!("({})", keys(elems)),
        ExprKind::MapLiteral(elems) => format!("{{{}}}", keys(elems)),
        ExprKind::SetLiteral(elems) => format!("#{{{}}}", keys(elems)),
        ExprKind::Array(arr) => format!("#[{}]", array(arr)),
        ExprKind::FixedArray(arr) => format!("[{}]", array(arr)),
        _ => format!("{:?}", expr.id),
    }
}

/// How a call's written arguments map onto the callee's parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Plan {
    /// Already positional and complete; leave the call alone.
    Unchanged,
    /// Take `args[from]` for each parameter, or splice its default.
    Reorder(Vec<Slot>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// Move the argument written at this index into this position.
    Arg(usize),
    /// Splice the parameter's declared default here.
    Default(usize),
}

/// A method call with labelled or omitted arguments, left as written until
/// the receiver's type is known.
#[derive(Debug, Clone)]
pub struct DeferredMethodCall {
    /// The call expression's node id.
    pub call: NodeId,
    /// The labels the caller wrote.
    written: Vec<gossamer_ast::NamedArg>,
}

/// One parameter of a standard-library function, as its source-facing
/// signature declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StdParam {
    /// The parameter's name, which a call may label an argument with.
    pub name: String,
    /// Its default, as written in the signature (`false`, `0`, `"x"`).
    pub default: Option<String>,
}

/// The parameters of the standard-library function a call's path names
/// (`["json", "encode"]`), when the path names one.
pub type StdParams<'a> = &'a dyn Fn(&[String]) -> Option<Vec<StdParam>>;

/// Rewrites every labelled or defaulted call in `sf` into positional
/// order, returning one diagnostic per call it could not and the method
/// calls whose rewrite waits on their receiver's type. `std_params` answers
/// a standard-library callee's parameters.
pub fn resolve_named_arguments(
    sf: &mut SourceFile,
    resolutions: &mut Resolutions,
    std_params: StdParams<'_>,
) -> (Vec<ResolveDiagnostic>, Vec<DeferredMethodCall>) {
    fold_const_defaults(sf, resolutions);
    let signatures = SignatureTable::of(sf, resolutions);
    let mut diagnostics = Vec::new();
    let scope = DefaultScope {
        resolutions,
        members: TypeMembers::of(&sf.items, resolutions),
    };
    for item in sf
        .items
        .iter()
        .filter(|item| gossamer_ast::cfg::item_is_active(&item.attrs))
    {
        check_defaults(item, &scope, &mut diagnostics);
    }
    let labels = std::mem::take(&mut sf.named_args);
    let mut ids = NodeIdGenerator::new();
    while ids.issued() < sf.next_node_id {
        let _ = ids.next();
    }
    let mut pass = Rewrite {
        signatures,
        resolutions,
        labels,
        ids: &mut ids,
        diagnostics,
        receiver: None,
        settle_all: false,
        deferred: Vec::new(),
        std_params: Some(std_params),
        module: Vec::new(),
    };
    pass.visit_source_file(sf);
    let diagnostics = std::mem::take(&mut pass.diagnostics);
    let deferred = std::mem::take(&mut pass.deferred);
    sf.next_node_id = ids.issued();
    (diagnostics, deferred)
}

/// Rewrites each deferred method call against the parameters of the type
/// its receiver turned out to have. `receiver` answers, for a call, the
/// name of that type, or of the trait bounding a type-parameter receiver, and
/// the empty name for a built-in type no `impl` names. A call it has no answer
/// for is returned to wait for another round, or settled here with what is
/// known when `settle_all` is set.
pub fn resolve_deferred_method_arguments(
    sf: &mut SourceFile,
    resolutions: &mut Resolutions,
    deferred: Vec<DeferredMethodCall>,
    receiver: &dyn Fn(NodeId) -> Option<String>,
    settle_all: bool,
) -> (Vec<ResolveDiagnostic>, Vec<DeferredMethodCall>) {
    let signatures = SignatureTable::of(sf, resolutions);
    let labels = deferred
        .into_iter()
        .map(|call| (call.call, call.written))
        .collect();
    let mut ids = NodeIdGenerator::new();
    while ids.issued() < sf.next_node_id {
        let _ = ids.next();
    }
    let mut pass = Rewrite {
        signatures,
        resolutions,
        labels,
        ids: &mut ids,
        diagnostics: Vec::new(),
        receiver: Some(receiver),
        settle_all,
        deferred: Vec::new(),
        std_params: None,
        module: Vec::new(),
    };
    pass.visit_source_file(sf);
    let diagnostics = std::mem::take(&mut pass.diagnostics);
    let waiting = std::mem::take(&mut pass.deferred);
    sf.next_node_id = ids.issued();
    (diagnostics, waiting)
}

/// Every callee's parameters, indexed both ways a call site can reach one.
#[derive(Debug, Default)]
struct SignatureTable {
    /// Free and module-level functions, by the definition a path
    /// resolves to.
    free: HashMap<DefId, Signature>,
    /// Methods and associated functions by `(owner type, name)`. An
    /// `impl` item carries no node id, so a path like `Point::new` is
    /// matched on the spelling of its qualifier instead of a definition.
    associated: HashMap<(String, String), Signature>,
    /// The methods by name alone, each with its owner. A method call's
    /// receiver type is not known until type checking, and a built-in type may
    /// answer the name too, so a call these would change waits for it.
    methods: HashMap<String, Vec<(String, Signature)>>,
    /// The types and traits the program declares.
    declared: HashSet<String>,
    /// The traits each type implements, whose provided methods it answers.
    implements: HashMap<String, Vec<String>>,
}

impl SignatureTable {
    fn of(sf: &SourceFile, resolutions: &Resolutions) -> Self {
        let mut signatures = Self::default();
        for item in sf
            .items
            .iter()
            .filter(|item| gossamer_ast::cfg::item_is_active(&item.attrs))
        {
            signatures.collect_item(item, resolutions);
        }
        signatures
    }

    fn record_associated(&mut self, owner: &str, decl: &FnDecl, resolutions: &Resolutions) {
        let sig = signature_of(decl, resolutions);
        self.associated
            .insert((owner.to_string(), decl.name.name.clone()), sig.clone());
        // Method syntax reaches only a function with a `self` receiver.
        if matches!(
            decl.params.first(),
            Some(gossamer_ast::FnParam::Receiver(_))
        ) {
            self.methods
                .entry(decl.name.name.clone())
                .or_default()
                .push((owner.to_string(), sig));
        }
    }

    fn collect_item(&mut self, item: &Item, resolutions: &Resolutions) {
        match &item.kind {
            ItemKind::Fn(decl) => {
                if let Some(def) = resolutions.definition_of(item.id) {
                    self.free.insert(def, signature_of(decl, resolutions));
                }
            }
            ItemKind::Mod(decl) => {
                if let ModBody::Inline(items) = &decl.body {
                    for inner in items
                        .iter()
                        .filter(|i| gossamer_ast::cfg::item_is_active(&i.attrs))
                    {
                        self.collect_item(inner, resolutions);
                    }
                }
            }
            ItemKind::Struct(decl) => {
                self.declared.insert(decl.name.name.clone());
            }
            ItemKind::Enum(decl) => {
                self.declared.insert(decl.name.name.clone());
            }
            ItemKind::TypeAlias(decl) => {
                self.declared.insert(decl.name.name.clone());
            }
            ItemKind::Impl(decl) => {
                let owner = type_head_name(&decl.self_ty);
                if let Some(segment) = decl
                    .trait_ref
                    .as_ref()
                    .and_then(|bound| bound.path.segments.last())
                {
                    self.implements
                        .entry(owner.clone())
                        .or_default()
                        .push(segment.name.name.clone());
                }
                for inner in &decl.items {
                    if let ImplItem::Fn(fn_decl) = inner {
                        self.record_associated(&owner, fn_decl, resolutions);
                    }
                }
            }
            ItemKind::Trait(decl) => {
                self.declared.insert(decl.name.name.clone());
                for inner in &decl.items {
                    if let TraitItem::Fn(fn_decl) = inner {
                        self.record_associated(&decl.name.name, fn_decl, resolutions);
                    }
                }
            }
            _ => {}
        }
    }

    /// The declarations of `method` a receiver of type `owner` reaches: its
    /// own, or those of the traits it implements.
    fn reached_from(&self, owner: &str, method: &str) -> Vec<&Signature> {
        let Some(candidates) = self.methods.get(method) else {
            return Vec::new();
        };
        let of = |name: &str| {
            candidates
                .iter()
                .filter(|(candidate, _)| candidate == name)
                .map(|(_, sig)| sig)
                .collect::<Vec<_>>()
        };
        let own = of(owner);
        if !own.is_empty() {
            return own;
        }
        self.implements
            .get(owner)
            .into_iter()
            .flatten()
            .flat_map(|provider| of(provider))
            .collect()
    }
}

/// Parameters of a compiler-known call, so a label on one binds the way a
/// label on a declared function does. `spawn` is the only one: it is a
/// primitive rather than a declaration, so nothing else would give
/// `spawn(f, reason: "..")` a parameter to bind against.
fn builtin_signature(path: &PathExpr) -> Option<Signature> {
    if path.segments.len() != 1 || path.segments[0].name.name != "spawn" {
        return None;
    }
    Some(Signature {
        names: vec!["f".to_string(), "reason".to_string()],
        defaults: vec![None, None],
        default_keys: vec![None, None],
    })
}

/// A standard-library function's parameters as a signature, when every
/// default it declares is a literal this pass can write at a call.
fn std_signature(params: &[StdParam], span: Span) -> Option<Signature> {
    let mut sig = Signature::default();
    for param in params {
        sig.names.push(param.name.clone());
        let default = match param.default.as_deref() {
            None => None,
            Some(text) => Some(Expr::new(
                NodeId::DUMMY,
                span,
                ExprKind::Literal(literal_default(text)?),
            )),
        };
        sig.default_keys.push(param.default.clone());
        sig.defaults.push(default);
    }
    Some(sig)
}

/// The literal a default's text spells.
fn literal_default(text: &str) -> Option<Literal> {
    let text = text.trim();
    match text {
        "true" => return Some(Literal::Bool(true)),
        "false" => return Some(Literal::Bool(false)),
        _ => {}
    }
    if let Some(inner) = text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
        return (!inner.contains(['"', '\\'])).then(|| Literal::String(inner.to_string()));
    }
    let unsigned_int = !text.is_empty() && text.chars().all(|c| c.is_ascii_digit() || c == '_');
    unsigned_int.then(|| Literal::Int(text.to_string()))
}

/// Reads a declaration's parameter names and defaults, dropping any
/// receiver - a method call's receiver is not one of its arguments.
fn signature_of(decl: &FnDecl, resolutions: &Resolutions) -> Signature {
    let mut sig = Signature::default();
    for param in &decl.params {
        if let FnParam::Typed {
            pattern, default, ..
        } = param
        {
            sig.names.push(binding_name(pattern));
            sig.defaults.push(default.as_deref().cloned());
            sig.default_keys
                .push(default.as_deref().map(|d| default_key(d, resolutions)));
        }
    }
    sig
}

struct Rewrite<'a> {
    signatures: SignatureTable,
    resolutions: &'a mut Resolutions,
    labels: HashMap<NodeId, Vec<gossamer_ast::NamedArg>>,
    ids: &'a mut NodeIdGenerator,
    diagnostics: Vec<ResolveDiagnostic>,
    /// The receiver's type for each deferred method call, once checked.
    /// `None` on the first pass, which defers those calls instead.
    receiver: Option<&'a dyn Fn(NodeId) -> Option<String>>,
    /// Whether a call whose receiver is still unknown is settled now rather
    /// than left for another round.
    settle_all: bool,
    deferred: Vec<DeferredMethodCall>,
    /// A standard-library callee's parameters, by its path.
    std_params: Option<StdParams<'a>>,
    /// The module whose items are being visited, from the unit root.
    module: Vec<String>,
}

impl VisitorMut for Rewrite<'_> {
    // The resolver leaves an inactive item unresolved, so its calls have no
    // callee to match a label against.
    fn visit_item(&mut self, item: &mut Item) {
        if !gossamer_ast::cfg::item_is_active(&item.attrs) {
            return;
        }
        let module = match &item.kind {
            gossamer_ast::ItemKind::Mod(decl) => Some(decl.name.name.clone()),
            _ => None,
        };
        if let Some(name) = &module {
            self.module.push(name.clone());
        }
        walk_item_mut(self, item);
        if module.is_some() {
            self.module.pop();
        }
    }

    fn visit_expr(&mut self, expr: &mut Expr) {
        walk_expr_mut(self, expr);
        let id = expr.id;
        let span = expr.span;
        // The second pass revisits only the calls the first one deferred.
        if self.receiver.is_some() && !self.labels.contains_key(&id) {
            return;
        }
        let written = self.labels.remove(&id).unwrap_or_default();
        let Some(sig) = self.signature_for(expr, &written, span) else {
            return;
        };
        let (ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. }) = &mut expr.kind
        else {
            return;
        };
        if written.is_empty() && !sig.has_defaults() {
            return;
        }
        match self.plan(&sig, &written, args.len(), span) {
            Some(Plan::Reorder(slots)) => {
                apply(args, &slots, &sig, self.ids, self.resolutions);
            }
            Some(Plan::Unchanged) | None => {}
        }
    }
}

impl Rewrite<'_> {
    /// Finds the callee's parameters, or reports why it could not.
    /// The segments of `path` with a head the module imported under another
    /// name (`use std::encoding::json as wire`) spelled as the module the
    /// standard items are keyed by.
    fn std_spelling(&self, path: &PathExpr) -> Vec<String> {
        let mut segments: Vec<String> = path.segments.iter().map(|s| s.name.name.clone()).collect();
        if segments.len() > 1
            && let Some(module) = self.resolutions.module_alias_in(&self.module, &segments[0])
        {
            let module: Vec<String> = module.split("::").map(str::to_string).collect();
            segments.splice(0..1, module);
        }
        segments
    }

    fn signature_for(
        &mut self,
        expr: &Expr,
        written: &[gossamer_ast::NamedArg],
        span: Span,
    ) -> Option<Signature> {
        match &expr.kind {
            ExprKind::Call { callee, .. } => {
                let ExprKind::Path(path) = &callee.kind else {
                    return self.unsupported_target(written, "this callee", span);
                };
                if let Some(def) = self.def_of(callee.id)
                    && let Some(sig) = self.signatures.free.get(&def)
                {
                    return Some(sig.clone());
                }
                // `Point::new(..)`: an `impl` item has no node id to resolve
                // against, so the qualifier's spelling selects the impl.
                if path.segments.len() >= 2 {
                    let owner = path.segments[path.segments.len() - 2].name.name.clone();
                    let name = path.segments[path.segments.len() - 1].name.name.clone();
                    if let Some(sig) = self.signatures.associated.get(&(owner, name)) {
                        return Some(sig.clone());
                    }
                }
                if let Some(sig) = builtin_signature(path) {
                    return Some(sig);
                }
                if let Some(std_params) = self.std_params {
                    let segments = self.std_spelling(path);
                    if let Some(params) = std_params(&segments)
                        && let Some(sig) = std_signature(&params, span)
                    {
                        return Some(sig);
                    }
                }
                self.unsupported_target(written, &describe_path(path), span)
            }
            ExprKind::MethodCall { name, args, .. } => {
                self.method_signature(expr.id, &name.name, args.len(), written, span)
            }
            _ => None,
        }
    }

    /// The parameters the method call `call` fills, or `None` when it needs no
    /// rewrite or has to wait for its receiver's type.
    fn method_signature(
        &mut self,
        call: NodeId,
        method: &str,
        arg_count: usize,
        written: &[gossamer_ast::NamedArg],
        span: Span,
    ) -> Option<Signature> {
        let candidates = self.signatures.methods.get(method)?;
        let (first_owner, first) = candidates.first()?;
        let omits = |sig: &Signature| arg_count < sig.names.len() && sig.has_defaults();
        if written.is_empty() && !candidates.iter().any(|(_, sig)| omits(sig)) {
            return None;
        }
        // A call that supplies every argument of one declaration by position,
        // and that no declaration's trailing defaults would complete, needs no
        // rewrite: the candidates share only a name with the receiver's type.
        let fills_defaults = |sig: &Signature| {
            arg_count < sig.names.len() && sig.defaults[arg_count..].iter().all(Option::is_some)
        };
        if written.is_empty()
            && candidates
                .iter()
                .any(|(_, sig)| arg_count == sig.names.len())
            && !candidates.iter().any(|(_, sig)| fills_defaults(sig))
        {
            return None;
        }
        let owner = self.receiver.and_then(|receiver| receiver(call));
        if self.receiver.is_none() || (owner.is_none() && !self.settle_all) {
            self.deferred.push(DeferredMethodCall {
                call,
                written: written.to_vec(),
            });
            return None;
        }
        let differing = candidates
            .iter()
            .find(|(_, sig)| !sig.rewrites_same_as(first));
        let reached = match &owner {
            Some(owner) => {
                let reached = self.signatures.reached_from(owner, method);
                // A built-in type answers the name with a method of its own,
                // which has nothing to rewrite.
                if reached.is_empty() && !self.signatures.declared.contains(owner) {
                    return None;
                }
                reached
            }
            None => Vec::new(),
        };
        if let Some((sig, rest)) = reached.split_first()
            && rest.iter().all(|other| other.rewrites_same_as(sig))
        {
            return Some((*sig).clone());
        }
        let Some((other_owner, _)) = differing else {
            return Some(first.clone());
        };
        // A receiver that declares none of these, or whose type is unknown,
        // has nothing to rewrite in a call naming no argument.
        if reached.is_empty() && (owner.is_some() || written.is_empty()) {
            return None;
        }
        self.diagnostics.push(ResolveDiagnostic::new(
            ResolveError::AmbiguousNamedArgument {
                method: method.to_string(),
                first: first_owner.clone(),
                second: other_owner.clone(),
            },
            span,
        ));
        None
    }

    fn unsupported_target(
        &mut self,
        written: &[gossamer_ast::NamedArg],
        what: &str,
        span: Span,
    ) -> Option<Signature> {
        if let Some(label) = written.first() {
            self.diagnostics.push(ResolveDiagnostic::new(
                ResolveError::NamedArgumentTarget {
                    name: label.name.name.clone(),
                    target: what.to_string(),
                },
                label.span,
            ));
            let _ = span;
        }
        None
    }

    fn def_of(&self, node: NodeId) -> Option<DefId> {
        match self.resolutions.get(node) {
            Some(Resolution::Def { def, .. }) => Some(def),
            Some(Resolution::Import { .. }) => self.resolutions.import_def(node),
            _ => None,
        }
    }

    /// Works out which written argument fills each parameter.
    fn plan(
        &mut self,
        sig: &Signature,
        written: &[gossamer_ast::NamedArg],
        arg_count: usize,
        span: Span,
    ) -> Option<Plan> {
        let labelled: HashMap<usize, &gossamer_ast::NamedArg> =
            written.iter().map(|l| (l.index, l)).collect();
        // A positional argument after a labelled one has no position left to
        // mean: the labels have already claimed parameters out of order.
        if let Some(first) = written.iter().map(|l| l.index).min()
            && (first..arg_count).any(|i| !labelled.contains_key(&i))
        {
            self.diagnostics.push(ResolveDiagnostic::new(
                ResolveError::PositionalAfterNamed,
                span,
            ));
            return None;
        }
        let mut slots: Vec<Option<Slot>> = vec![None; sig.names.len()];
        for i in 0..arg_count {
            let target = match labelled.get(&i) {
                Some(label) => {
                    let Some(position) = sig.names.iter().position(|n| *n == label.name.name)
                    else {
                        self.diagnostics.push(ResolveDiagnostic::new(
                            ResolveError::UnknownNamedArgument {
                                name: label.name.name.clone(),
                                expected: sig.names.join("`, `"),
                            },
                            label.span,
                        ));
                        return None;
                    };
                    if slots[position].is_some() {
                        self.diagnostics.push(ResolveDiagnostic::new(
                            ResolveError::DuplicateNamedArgument {
                                name: label.name.name.clone(),
                            },
                            label.span,
                        ));
                        return None;
                    }
                    position
                }
                // Unlabelled arguments keep the position they were written in.
                None if i < sig.names.len() => i,
                // More arguments than parameters is an arity error, and the
                // checker reports arity with the types in hand.
                None => return None,
            };
            slots[target] = Some(Slot::Arg(i));
        }
        // A parameter with no argument and no default. Arity alone cannot
        // explain this once names and defaults are in play - the call may
        // have the right number of arguments and still miss a parameter, or
        // omit one that has no default - so name the parameters instead.
        let missing: Vec<&str> = slots
            .iter()
            .enumerate()
            .filter(|(position, slot)| slot.is_none() && sig.defaults[*position].is_none())
            .map(|(position, _)| sig.names[position].as_str())
            .collect();
        if !missing.is_empty() {
            let optional: Vec<String> = sig
                .names
                .iter()
                .enumerate()
                .filter(|(position, _)| sig.defaults[*position].is_some())
                .map(|(_, name)| format!("`{name}`"))
                .collect();
            self.diagnostics.push(ResolveDiagnostic::new(
                ResolveError::MissingRequiredArgument {
                    missing: missing
                        .iter()
                        .map(|name| format!("`{name}`"))
                        .collect::<Vec<_>>()
                        .join(", "),
                    plural: missing.len() > 1,
                    optional: optional.join(", "),
                },
                span,
            ));
            return None;
        }
        let mut out = Vec::with_capacity(slots.len());
        for (position, slot) in slots.iter().enumerate() {
            match slot {
                Some(slot) => out.push(*slot),
                None if sig.defaults[position].is_some() => out.push(Slot::Default(position)),
                // Every remaining gap was reported above.
                None => return None,
            }
        }
        if out
            .iter()
            .enumerate()
            .all(|(position, slot)| *slot == Slot::Arg(position))
        {
            return Some(Plan::Unchanged);
        }
        Some(Plan::Reorder(out))
    }
}

/// Rebuilds `args` in declared order, splicing defaults for the gaps.
fn apply(
    args: &mut Vec<Expr>,
    slots: &[Slot],
    sig: &Signature,
    ids: &mut NodeIdGenerator,
    resolutions: &mut Resolutions,
) {
    let mut taken: Vec<Option<Expr>> = args.drain(..).map(Some).collect();
    for slot in slots {
        match slot {
            Slot::Arg(i) => {
                if let Some(expr) = taken.get_mut(*i).and_then(Option::take) {
                    args.push(expr);
                }
            }
            Slot::Default(position) => {
                if let Some(default) = &sig.defaults[*position] {
                    args.push(fresh_copy(default, ids, resolutions));
                }
            }
        }
    }
}

/// Copies a default expression for one call site, giving every node an id
/// no other node holds. Each copied node resolves as its original does, so
/// a name in the default means what it means where the function is
/// declared, whatever the call site has in scope.
fn fresh_copy(expr: &Expr, ids: &mut NodeIdGenerator, resolutions: &mut Resolutions) -> Expr {
    fresh_copy_with_labels(expr, ids, resolutions, None)
}

/// [`fresh_copy`], also giving each copied call the argument labels its
/// original carries in `labels`, so the copy is rewritten like a call
/// written where it lands.
pub(crate) fn fresh_copy_with_labels(
    expr: &Expr,
    ids: &mut NodeIdGenerator,
    resolutions: &mut Resolutions,
    labels: Option<&mut HashMap<NodeId, Vec<gossamer_ast::NamedArg>>>,
) -> Expr {
    let mut copy = expr.clone();
    let mut renumber = Renumber {
        ids,
        resolutions,
        labels,
        bindings: HashMap::new(),
    };
    renumber.visit_expr(&mut copy);
    copy
}

struct Renumber<'a> {
    ids: &'a mut NodeIdGenerator,
    resolutions: &'a mut Resolutions,
    labels: Option<&'a mut HashMap<NodeId, Vec<gossamer_ast::NamedArg>>>,
    /// Each pattern the copy binds through, by its original id, so a name
    /// bound inside the copy reads the copy's own binding.
    bindings: HashMap<NodeId, NodeId>,
}

impl VisitorMut for Renumber<'_> {
    fn visit_pattern(&mut self, pattern: &mut gossamer_ast::Pattern) {
        let copy = self.ids.next();
        if let Some(resolution) = self.resolutions.get(pattern.id) {
            self.resolutions.insert(copy, resolution);
        }
        self.bindings.insert(pattern.id, copy);
        pattern.id = copy;
        gossamer_ast::visitor::walk_pattern_mut(self, pattern);
    }

    fn visit_expr(&mut self, expr: &mut Expr) {
        let copy = self.ids.next();
        match self.resolutions.get(expr.id) {
            Some(Resolution::Local(binding)) if self.bindings.contains_key(&binding) => {
                self.resolutions
                    .insert(copy, Resolution::Local(self.bindings[&binding]));
            }
            Some(resolution) => self.resolutions.insert(copy, resolution),
            None => {}
        }
        if let Some(def) = self.resolutions.import_def(expr.id) {
            self.resolutions.insert_import_def(copy, def);
        }
        if let Some(labels) = self.labels.as_deref_mut()
            && let Some(written) = labels.get(&expr.id).cloned()
        {
            labels.insert(copy, written);
        }
        if let ExprKind::Path(path) | ExprKind::Struct { path, .. } = &mut expr.kind
            && spell_from_root(path, expr.id, self.resolutions)
            && let Some(Resolution::Import { .. }) = self.resolutions.get(expr.id)
            && let (Some(def), Some(kind)) = (
                target_def(expr.id, self.resolutions),
                target_kind(expr.id, self.resolutions),
            )
        {
            // The respelled path names the item from the root, not through
            // the import the default was written beside, which belongs to
            // the module it was declared in.
            self.resolutions.insert(copy, Resolution::Def { def, kind });
        }
        expr.id = copy;
        walk_expr_mut(self, expr);
    }
}

/// Respells `path`, written where a default is declared and resolved at
/// `node`, as a `crate::` path to the same definition. Every tier reads a
/// copy spliced into another module by its spelling, and that spelling
/// names the same item from any module. A qualified path resolves to the
/// item at its head, so the members written after that item follow it
/// unchanged; a prelude name or a limit keeps its spelling.
/// Answers whether it respelled the path.
fn spell_from_root(path: &mut PathExpr, node: NodeId, resolutions: &Resolutions) -> bool {
    let Some(home) = target_def(node, resolutions).and_then(|def| resolutions.path_of(def)) else {
        return false;
    };
    let Some((name, modules)) = home.split_last() else {
        return false;
    };
    let written = &path.segments;
    // The written segment naming the item itself; an import alias names it
    // by another spelling, in which case the alias is the first segment.
    let at = written
        .iter()
        .rposition(|segment| segment.name.name == *name)
        .unwrap_or(0);
    let mut item = written[at].clone();
    item.name.name.clone_from(name);
    let mut segments = Vec::with_capacity(modules.len() + written.len() + 1);
    segments.push(PathSegment::new("crate"));
    segments.extend(modules.iter().map(PathSegment::new));
    segments.push(item);
    segments.extend(written[at + 1..].iter().cloned());
    path.segments = segments;
    true
}

/// The `const` items a parameter default may name: module-level ones by
/// their definition and by `(module path, name)`, associated ones by
/// `(owner type, name)`.
#[derive(Default)]
struct ConstTable<'a> {
    items: HashMap<DefId, &'a Expr>,
    scoped: HashMap<(Vec<String>, String), &'a Expr>,
    associated: HashMap<(String, String), &'a Expr>,
}

impl<'a> ConstTable<'a> {
    fn collect(&mut self, items: &'a [Item], resolutions: &Resolutions, module: &[String]) {
        for item in items
            .iter()
            .filter(|item| gossamer_ast::cfg::item_is_active(&item.attrs))
        {
            match &item.kind {
                ItemKind::Const(decl) => {
                    if let Some(def) = resolutions.definition_of(item.id) {
                        self.items.insert(def, &decl.value);
                    }
                    self.scoped
                        .insert((module.to_vec(), decl.name.name.clone()), &decl.value);
                }
                ItemKind::Mod(decl) => {
                    if let ModBody::Inline(inner) = &decl.body {
                        let mut path = module.to_vec();
                        path.push(decl.name.name.clone());
                        self.collect(inner, resolutions, &path);
                    }
                }
                ItemKind::Impl(decl) => {
                    let owner = type_head_name(&decl.self_ty);
                    for inner in &decl.items {
                        if let ImplItem::Const { name, value, .. } = inner {
                            self.associated
                                .insert((owner.clone(), name.name.clone()), value);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// The const a path names from `module`: by its resolution, else by
    /// name in `module` or the module path it spells, else as an associated
    /// const `Type::NAME`.
    fn lookup(
        &self,
        expr: &Expr,
        path: &PathExpr,
        resolutions: &Resolutions,
        module: &[String],
    ) -> Option<(&'a Expr, Vec<String>)> {
        if let Some(Resolution::Def { def, .. }) = resolutions.get(expr.id)
            && let Some(value) = self.items.get(&def)
        {
            return Some((value, module.to_vec()));
        }
        let names: Vec<String> = path.segments.iter().map(|s| s.name.name.clone()).collect();
        let (last, prefix) = names.split_last()?;
        let mut within: Vec<String> = match prefix.first().map(String::as_str) {
            Some("crate") => prefix[1..].to_vec(),
            Some("super") => {
                let mut up = module.to_vec();
                up.pop();
                up.extend(prefix[1..].iter().cloned());
                up
            }
            _ => {
                let mut nested = module.to_vec();
                nested.extend(prefix.iter().cloned());
                nested
            }
        };
        if let Some(value) = self.scoped.get(&(within.clone(), last.clone())) {
            return Some((value, within));
        }
        if let [owner] = prefix
            && let Some(value) = self.associated.get(&(owner.clone(), last.clone()))
        {
            return Some((value, module.to_vec()));
        }
        // A path written from the package root.
        within = prefix.to_vec();
        self.scoped
            .get(&(within.clone(), last.clone()))
            .map(|value| (*value, within))
    }

    /// The constant `expr` evaluates to as a literal expression: a literal,
    /// a negated number, a `const` path, or integer arithmetic over those,
    /// with paths resolved from `module`. `depth` bounds a chain of consts
    /// naming each other.
    fn fold(
        &self,
        expr: &Expr,
        resolutions: &Resolutions,
        module: &[String],
        depth: usize,
    ) -> Option<Folded> {
        if depth > 32 {
            return None;
        }
        match &expr.kind {
            ExprKind::Literal(Literal::Int(text)) => parse_int(text).map(Folded::Int),
            ExprKind::Literal(lit) => Some(Folded::Other(lit.clone())),
            ExprKind::Unary {
                op: gossamer_ast::UnaryOp::Neg,
                operand,
            } => match self.fold(operand, resolutions, module, depth + 1)? {
                Folded::Int(n) => n.checked_neg().map(Folded::Int),
                Folded::Other(Literal::Float(text)) => Some(Folded::Other(Literal::Float(
                    text.strip_prefix('-')
                        .map_or_else(|| format!("-{text}"), str::to_string),
                ))),
                Folded::Other(_) => None,
            },
            ExprKind::Path(path) => {
                let (value, declared_in) = self.lookup(expr, path, resolutions, module)?;
                self.fold(value, resolutions, &declared_in, depth + 1)
            }
            ExprKind::Binary { op, lhs, rhs } => {
                use gossamer_ast::BinaryOp as B;
                let (Folded::Int(a), Folded::Int(b)) = (
                    self.fold(lhs, resolutions, module, depth + 1)?,
                    self.fold(rhs, resolutions, module, depth + 1)?,
                ) else {
                    return None;
                };
                let value = match op {
                    B::Add => a.checked_add(b),
                    B::Sub => a.checked_sub(b),
                    B::Mul => a.checked_mul(b),
                    B::Div => a.checked_div(b),
                    B::Rem => a.checked_rem(b),
                    B::BitAnd => Some(a & b),
                    B::BitOr => Some(a | b),
                    B::BitXor => Some(a ^ b),
                    B::Shl => u32::try_from(b).ok().and_then(|b| a.checked_shl(b)),
                    B::Shr => u32::try_from(b).ok().and_then(|b| a.checked_shr(b)),
                    _ => None,
                }?;
                Some(Folded::Int(value))
            }
            _ => None,
        }
    }
}

/// A constant default's folded value.
enum Folded {
    /// An integer, in a range every integer type's literal fits.
    Int(i128),
    /// Any other literal, as written.
    Other(Literal),
}

/// The value of an integer literal's spelling: radix prefix and
/// underscores included; a typed suffix leaves it unfolded.
fn parse_int(text: &str) -> Option<i128> {
    let digits: String = text.chars().filter(|c| *c != '_').collect();
    let (radix, digits) = match digits.get(..2) {
        Some("0x" | "0X") => (16, &digits[2..]),
        Some("0o" | "0O") => (8, &digits[2..]),
        Some("0b" | "0B") => (2, &digits[2..]),
        _ => (10, digits.as_str()),
    };
    i128::from_str_radix(digits, radix).ok()
}

/// Rewrites each parameter default that names a `const` - or computes one
/// from consts and literals - into the literal it evaluates to, resolved
/// where the function is declared. A call site splices the literal, so a
/// `DEFAULT_TIMEOUT` in scope there cannot stand in for the declaration's.
fn fold_const_defaults(sf: &mut SourceFile, resolutions: &Resolutions) {
    let mut folded: HashMap<NodeId, Expr> = HashMap::new();
    {
        let mut table = ConstTable::default();
        table.collect(&sf.items, resolutions, &[]);
        let mut visit = |decl: &FnDecl, module: &[String]| {
            for param in &decl.params {
                if let FnParam::Typed {
                    default: Some(default),
                    ..
                } = param
                    && !is_literal_default(default)
                    && let Some(value) = table.fold(default, resolutions, module, 0)
                {
                    folded.insert(default.id, folded_expr(value, default));
                }
            }
        };
        for_each_fn_decl(&sf.items, &[], &mut visit);
    }
    if folded.is_empty() {
        return;
    }
    for_each_fn_decl_mut(&mut sf.items, &mut |decl: &mut FnDecl| {
        for param in &mut decl.params {
            if let FnParam::Typed {
                default: Some(default),
                ..
            } = param
                && let Some(value) = folded.remove(&default.id)
            {
                **default = value;
            }
        }
    });
}

/// The literal expression a folded value is spelled as, in the place of
/// `original`.
fn folded_expr(value: Folded, original: &Expr) -> Expr {
    let literal = |lit: Literal| Expr::new(original.id, original.span, ExprKind::Literal(lit));
    match value {
        Folded::Int(n) if n < 0 => Expr::new(
            original.id,
            original.span,
            ExprKind::Unary {
                op: gossamer_ast::UnaryOp::Neg,
                operand: Box::new(literal(Literal::Int(n.unsigned_abs().to_string()))),
            },
        ),
        Folded::Int(n) => literal(Literal::Int(n.to_string())),
        Folded::Other(Literal::Float(text)) if text.starts_with('-') => Expr::new(
            original.id,
            original.span,
            ExprKind::Unary {
                op: gossamer_ast::UnaryOp::Neg,
                operand: Box::new(literal(Literal::Float(text[1..].to_string()))),
            },
        ),
        Folded::Other(lit) => literal(lit),
    }
}

/// Calls `f` on every function declaration reachable from `items`, with
/// the inline-module path it is declared in: free functions, functions in
/// inline modules, and `impl` and `trait` methods.
fn for_each_fn_decl<'a>(
    items: &'a [Item],
    module: &[String],
    f: &mut impl FnMut(&'a FnDecl, &[String]),
) {
    for item in items
        .iter()
        .filter(|item| gossamer_ast::cfg::item_is_active(&item.attrs))
    {
        match &item.kind {
            ItemKind::Fn(decl) => f(decl, module),
            ItemKind::Mod(decl) => {
                if let ModBody::Inline(inner) = &decl.body {
                    let mut path = module.to_vec();
                    path.push(decl.name.name.clone());
                    for_each_fn_decl(inner, &path, f);
                }
            }
            ItemKind::Impl(decl) => {
                for inner in &decl.items {
                    if let ImplItem::Fn(fn_decl) = inner {
                        f(fn_decl, module);
                    }
                }
            }
            ItemKind::Trait(decl) => {
                for inner in &decl.items {
                    if let TraitItem::Fn(fn_decl) = inner {
                        f(fn_decl, module);
                    }
                }
            }
            _ => {}
        }
    }
}

/// [`for_each_fn_decl`], mutably.
fn for_each_fn_decl_mut(items: &mut [Item], f: &mut impl FnMut(&mut FnDecl)) {
    for item in items
        .iter_mut()
        .filter(|item| gossamer_ast::cfg::item_is_active(&item.attrs))
    {
        match &mut item.kind {
            ItemKind::Fn(decl) => f(decl),
            ItemKind::Mod(decl) => {
                if let ModBody::Inline(inner) = &mut decl.body {
                    for_each_fn_decl_mut(inner, f);
                }
            }
            ItemKind::Impl(decl) => {
                for inner in &mut decl.items {
                    if let ImplItem::Fn(fn_decl) = inner {
                        f(fn_decl);
                    }
                }
            }
            ItemKind::Trait(decl) => {
                for inner in &mut decl.items {
                    if let TraitItem::Fn(fn_decl) = inner {
                        f(fn_decl);
                    }
                }
            }
            _ => {}
        }
    }
}

/// True for a default that is a literal, optionally negated, or a
/// `comptime` block: the forms [`fold_const_defaults`] leaves as they are.
fn is_literal_default(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Literal(_) => true,
        // The comptime fold evaluates the block where the default is written
        // and splices its value there, before any call receives it.
        ExprKind::Block(block) => block.is_comptime(),
        ExprKind::Unary { op, operand } => {
            matches!(op, gossamer_ast::UnaryOp::Neg)
                && matches!(
                    operand.kind,
                    ExprKind::Literal(Literal::Int(_) | Literal::Float(_))
                )
        }
        _ => false,
    }
}

/// What a parameter default is checked against: the resolutions of the
/// names it uses and the members those names can reach through a type.
struct DefaultScope<'a> {
    resolutions: &'a Resolutions,
    members: TypeMembers,
}

/// The variants a qualified path can name through the enum at its head,
/// which is all such a path resolves to. An associated const read was
/// rewritten to the const it names before this pass.
#[derive(Debug, Default)]
struct TypeMembers {
    /// Each enum's variant names, by the enum's definition.
    variants: HashMap<DefId, Vec<String>>,
}

impl TypeMembers {
    fn of(items: &[Item], resolutions: &Resolutions) -> Self {
        let mut members = Self::default();
        members.collect(items, resolutions);
        members
    }

    fn collect(&mut self, items: &[Item], resolutions: &Resolutions) {
        for item in items
            .iter()
            .filter(|item| gossamer_ast::cfg::item_is_active(&item.attrs))
        {
            match &item.kind {
                ItemKind::Enum(decl) => {
                    if let Some(def) = resolutions.definition_of(item.id) {
                        let names = decl.variants.iter().map(|v| v.name.name.clone());
                        self.variants.insert(def, names.collect());
                    }
                }
                ItemKind::Mod(decl) => {
                    if let ModBody::Inline(inner) = &decl.body {
                        self.collect(inner, resolutions);
                    }
                }
                _ => {}
            }
        }
    }
}

/// What a path written in a default names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Named {
    /// A value: a const, a function, a limit such as `i64::MAX`, or `None`.
    Value,
    /// A variant or struct, which a call constructs.
    Constructor,
    /// Anything a call to it would compute at run time, or a local.
    Other,
}

impl DefaultScope<'_> {
    /// True for the expression forms a parameter default accepts once
    /// [`fold_const_defaults`] has run: a literal, a const, a function, a
    /// limit such as `i64::MAX`, a variant or unit struct, and a variant
    /// or struct construction, tuple, array, or collection literal built
    /// from those. Each holds a value known while compiling, and every name
    /// in it keeps the resolution it has where the function is declared.
    fn is_constant(&self, expr: &Expr) -> bool {
        let all = |exprs: &[Expr]| exprs.iter().all(|e| self.is_constant(e));
        let array = |arr: &ArrayExpr| match arr {
            ArrayExpr::List(elems) => all(elems),
            ArrayExpr::Repeat { value, count } => {
                self.is_constant(value) && self.is_constant(count)
            }
        };
        match &expr.kind {
            ExprKind::Literal(_) | ExprKind::Block(_) | ExprKind::Unary { .. } => {
                is_literal_default(expr)
            }
            ExprKind::Path(path) => self.named(expr.id, path) != Named::Other,
            ExprKind::Call { callee, args } => {
                let ExprKind::Path(path) = &callee.kind else {
                    return false;
                };
                // A struct literal's left-out field reads its declared default,
                // which runs afresh at every construction, as it does wherever
                // the literal is written.
                let field_default = args.is_empty()
                    && path
                        .segments
                        .last()
                        .is_some_and(|s| gossamer_ast::is_field_default_fn_name(&s.name.name));
                field_default || (self.named(callee.id, path) == Named::Constructor && all(args))
            }
            ExprKind::Struct {
                fields, base: None, ..
            } => fields.iter().all(|field| {
                field
                    .value
                    .as_ref()
                    .is_some_and(|value| self.is_constant(value))
            }),
            ExprKind::Tuple(elems) | ExprKind::MapLiteral(elems) | ExprKind::SetLiteral(elems) => {
                all(elems)
            }
            ExprKind::Array(arr) | ExprKind::FixedArray(arr) => array(arr),
            _ => false,
        }
    }

    /// What the path `path`, written at `node`, names.
    fn named(&self, node: NodeId, path: &PathExpr) -> Named {
        let spelled = describe_path(path);
        match self.resolutions.get(node) {
            Some(Resolution::Primitive(_)) if path.segments.len() > 1 => return Named::Value,
            Some(Resolution::Import { use_id }) if use_id == PRELUDE_SENTINEL => {
                return match spelled.as_str() {
                    "None" => Named::Value,
                    "Some" | "Ok" | "Err" => Named::Constructor,
                    _ => Named::Other,
                };
            }
            _ => {}
        }
        let (Some(def), Some(kind)) = (
            target_def(node, self.resolutions),
            target_kind(node, self.resolutions),
        ) else {
            return Named::Other;
        };
        let qualified = path.segments.len() > 1;
        let member = path.segments.last().map(|s| s.name.name.as_str());
        match kind {
            DefKind::Const | DefKind::Fn => Named::Value,
            DefKind::Variant => Named::Constructor,
            DefKind::Struct if !qualified => Named::Constructor,
            DefKind::Enum
                if qualified
                    && self.members.variants.get(&def).is_some_and(|names| {
                        member.is_some_and(|m| names.iter().any(|n| n == m))
                    }) =>
            {
                Named::Constructor
            }
            _ => Named::Other,
        }
    }
}

/// The definition the path at `node` names, through an import if need be.
pub(crate) fn target_def(node: NodeId, resolutions: &Resolutions) -> Option<DefId> {
    match resolutions.get(node)? {
        Resolution::Def { def, .. } => Some(def),
        Resolution::Import { .. } => resolutions.import_def(node),
        _ => None,
    }
}

/// The kind of definition the path at `node` names.
fn target_kind(node: NodeId, resolutions: &Resolutions) -> Option<DefKind> {
    match resolutions.get(node)? {
        Resolution::Def { kind, .. } => Some(kind),
        Resolution::Import { .. } => resolutions
            .import_def(node)
            .and_then(|def| resolutions.kind_of(def)),
        _ => None,
    }
}

/// Reports any parameter default that is not a constant, everywhere a
/// declaration can appear.
fn check_defaults(item: &Item, scope: &DefaultScope<'_>, out: &mut Vec<ResolveDiagnostic>) {
    match &item.kind {
        ItemKind::Fn(decl) => check_fn_defaults(decl, scope, out),
        ItemKind::Mod(decl) => {
            if let ModBody::Inline(items) = &decl.body {
                for inner in items
                    .iter()
                    .filter(|i| gossamer_ast::cfg::item_is_active(&i.attrs))
                {
                    check_defaults(inner, scope, out);
                }
            }
        }
        ItemKind::Impl(decl) => {
            for inner in &decl.items {
                if let ImplItem::Fn(fn_decl) = inner {
                    check_fn_defaults(fn_decl, scope, out);
                }
            }
        }
        ItemKind::Trait(decl) => {
            for inner in &decl.items {
                if let TraitItem::Fn(fn_decl) = inner {
                    check_fn_defaults(fn_decl, scope, out);
                }
            }
        }
        _ => {}
    }
}

fn check_fn_defaults(decl: &FnDecl, scope: &DefaultScope<'_>, out: &mut Vec<ResolveDiagnostic>) {
    for param in &decl.params {
        if let FnParam::Typed {
            pattern, default, ..
        } = param
            && let Some(default) = default
            && !scope.is_constant(default)
        {
            out.push(ResolveDiagnostic::new(
                ResolveError::NonConstantDefault {
                    name: binding_name(pattern),
                },
                default.span,
            ));
        }
    }
}

/// The name a parameter's pattern binds, or an empty string for a
/// pattern with no single name - a destructuring parameter has no label
/// to be called by.
fn binding_name(pattern: &gossamer_ast::Pattern) -> String {
    match &pattern.kind {
        gossamer_ast::PatternKind::Ident { name, .. } => name.name.clone(),
        _ => String::new(),
    }
}

/// The head name of an `impl` block's self type, used to match a
/// `Type::assoc(..)` path against the impl that declares it.
pub(crate) fn type_head_name(ty: &Type) -> String {
    match &ty.kind {
        TypeKind::Path(path) => path
            .segments
            .last()
            .map(|s| s.name.name.clone())
            .unwrap_or_default(),
        _ => String::new(),
    }
}

fn describe_path(path: &PathExpr) -> String {
    path.segments
        .iter()
        .map(|s| s.name.name.as_str())
        .collect::<Vec<_>>()
        .join("::")
}
