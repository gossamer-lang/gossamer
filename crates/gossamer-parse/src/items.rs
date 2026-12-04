//! Top-level item parsing: functions, structs, enums, traits, impls,
//! type aliases, constants, statics, and modules.

#![forbid(unsafe_code)]

use gossamer_ast::{
    Attribute, Attrs, ConstDecl, EnumDecl, EnumVariant, Expr, ExprKind, FnDecl, FnParam, Generics,
    Ident, ImplDecl, ImplItem, Item, ItemKind, ModBody, ModDecl, Mutability, Receiver, StaticDecl,
    StructBody, StructDecl, StructField, TraitBound, TraitDecl, TraitItem, TupleField,
    TypeAliasDecl, TypePath, TypePathSegment, Visibility, WhereClause,
};
use gossamer_lex::{Keyword, Punct, Span, TokenKind};

use crate::diagnostic::ParseError;
use crate::parser::Parser;

/// Type spelling for an initialiser whose type is known from its syntax
/// alone, used to name a concrete type in a missing-annotation diagnostic.
fn literal_type_name(value: &Expr) -> Option<&'static str> {
    use gossamer_ast::Literal;
    let inner = match &value.kind {
        ExprKind::Unary { operand, .. } => &operand.kind,
        other => other,
    };
    let ExprKind::Literal(literal) = inner else {
        return None;
    };
    Some(match literal {
        Literal::Int(_) => "i64",
        Literal::Float(_) => "f64",
        Literal::String(_) | Literal::RawString { .. } => "String",
        Literal::Char(_) => "char",
        Literal::Byte(_) => "u8",
        Literal::Bool(_) => "bool",
        Literal::ByteString(_) | Literal::RawByteString { .. } | Literal::Unit => return None,
    })
}

fn empty_enum_decl(
    name: Ident,
    generics: Generics,
    where_clause: WhereClause,
    repr: gossamer_ast::EnumRepr,
) -> EnumDecl {
    EnumDecl {
        name,
        generics,
        where_clause,
        variants: Vec::new(),
        repr,
        traits: Vec::new(),
        items: Vec::new(),
    }
}

impl Parser<'_> {
    /// Parses a visibility annotation: nothing, `pub`, or `pub(package)`.
    ///
    /// Rust's other restriction forms (`pub(crate)`, `pub(super)`,
    /// `pub(self)`, `pub(in path)`) are reported against `pub(package)`, the
    /// one restricted spelling the language has. A parenthesis opening with
    /// anything else begins the type of a `pub` tuple field, as in
    /// `struct P(pub (i64, i64))`.
    fn parse_visibility(&mut self) -> Visibility {
        if !self.eat_keyword(Keyword::Pub) {
            return Visibility::Inherited;
        }
        let restriction = matches!(
            self.peek_nth(1).kind,
            TokenKind::Keyword(
                Keyword::Package
                    | Keyword::Crate
                    | Keyword::Super
                    | Keyword::SelfLower
                    | Keyword::In
            )
        );
        if !self.at_punct(Punct::LParen) || !restriction {
            return Visibility::Public;
        }
        let start = self.peek_span();
        self.eat_punct(Punct::LParen);
        if self.at_keyword(Keyword::Package) {
            self.bump();
            if self.eat_punct(Punct::RParen) {
                return Visibility::Package;
            }
        }
        let written = self.visibility_restriction_text();
        let span = self.join(start, self.last_span());
        self.record(
            ParseError::UnsupportedVisibilityRestriction { written },
            span,
        );
        Visibility::Package
    }

    /// Consumes the tokens of a `pub(..)` restriction up to its closing
    /// parenthesis and returns them as written.
    fn visibility_restriction_text(&mut self) -> String {
        let mut written = String::new();
        let mut depth = 1usize;
        while !self.at_eof() {
            if self.at_punct(Punct::LParen) {
                depth += 1;
            } else if self.at_punct(Punct::RParen) {
                depth -= 1;
                self.bump();
                if depth == 0 {
                    break;
                }
                written.push(')');
                continue;
            }
            if !written.is_empty() {
                written.push(' ');
            }
            written.push_str(&self.token_source_text());
            self.bump();
        }
        written
    }

    /// The next token exactly as the source spells it.
    fn token_source_text(&self) -> String {
        match &self.peek().kind {
            TokenKind::Keyword(keyword) => keyword.as_str().to_string(),
            _ => self.peek_text(),
        }
    }

    /// Parses a single top-level item.
    /// Parses the item at the cursor; an `unsafe extern "C" { ... }` block
    /// answers one `fn` item per declaration in it.
    pub(crate) fn parse_item_group(&mut self) -> Vec<Item> {
        let start_span = self.peek_span();
        let attrs = self.parse_attrs();
        let visibility = self.parse_visibility();
        if self.at_keyword(Keyword::Unsafe)
            && matches!(self.peek_nth(1).kind, TokenKind::Keyword(Keyword::Extern))
            && ((matches!(self.peek_nth(2).kind, TokenKind::StringLit)
                && self.peek_nth_is_punct(3, Punct::LBrace))
                || self.peek_nth_is_punct(2, Punct::LBrace))
        {
            return self.parse_extern_block(start_span, &attrs);
        }
        if self.at_keyword(Keyword::Extern)
            && matches!(self.peek_nth(1).kind, TokenKind::StringLit)
            && matches!(self.peek_nth(2).kind, TokenKind::Keyword(Keyword::Fn))
        {
            return vec![self.parse_extern_fn_definition(start_span, attrs, visibility)];
        }
        vec![self.parse_item_after(start_span, attrs, visibility)]
    }

    /// `extern "C" fn name(..) { .. }`: GP0016 with the rewrite to
    /// `#[export] fn`, which takes a lone `#[no_mangle]` before it along. The
    /// function itself is parsed as written, so the rest of it still checks.
    fn parse_extern_fn_definition(
        &mut self,
        start_span: gossamer_lex::Span,
        attrs: Attrs,
        visibility: Visibility,
    ) -> Item {
        let extern_span = self.peek_span();
        self.bump(); // `extern`
        let abi_span = self.peek_span();
        self.bump(); // the ABI string
        let lone_no_mangle = attrs.inner.is_empty()
            && matches!(attrs.outer.as_slice(), [only] if only.is_word("no_mangle"))
            && visibility == Visibility::Inherited;
        let from = if lone_no_mangle {
            start_span
        } else {
            extern_span
        };
        let span = self.join(from, abi_span);
        self.record(ParseError::ExternFnDefinition, span);
        self.parse_item_after(start_span, attrs, visibility)
    }

    /// `unsafe extern "C" { fn name(params) -> ret ... }`: each declaration
    /// becomes a bodyless `fn` item carrying the block's attributes and ABI.
    fn parse_extern_block(
        &mut self,
        start_span: gossamer_lex::Span,
        block_attrs: &Attrs,
    ) -> Vec<Item> {
        self.bump(); // `unsafe`
        let extern_span = self.peek_span();
        self.bump(); // `extern`
        let abi = if self.at_punct(Punct::LBrace) {
            // The ABI is written out; the block is read as `"C"` so its
            // declarations are still checked.
            self.record(ParseError::ExternReserved, extern_span);
            "C".to_string()
        } else {
            let abi_span = self.peek_span();
            let abi = self.slice(abi_span).trim_matches('"').to_string();
            self.bump();
            if !matches!(abi.as_str(), "C" | "system") {
                self.record(ParseError::ExternReserved, abi_span);
            }
            abi
        };
        self.expect_punct(Punct::LBrace, "to open the extern block");
        let mut items = Vec::new();
        while !self.at_eof() && !self.at_punct(Punct::RBrace) {
            let before = self.checkpoint_public();
            let item_start = self.peek_span();
            let mut attrs = block_attrs.clone();
            attrs.outer.extend(self.parse_attrs().outer);
            let visibility = self.parse_visibility();
            if self.at_keyword(Keyword::Type) {
                items.push(self.parse_foreign_type(item_start, attrs, visibility));
                continue;
            }
            if self.at_keyword(Keyword::Static) {
                items.push(self.parse_foreign_static(item_start, attrs, visibility));
                continue;
            }
            if !self.at_keyword(Keyword::Fn) {
                self.record(ParseError::ExternItemShape, self.peek_span());
                self.recover_to_item_start();
                if self.checkpoint_public() == before {
                    self.bump();
                }
                continue;
            }
            let mut decl = self.parse_fn_decl(visibility);
            if decl.body.is_some() || !decl.generics.params.is_empty() {
                self.record(ParseError::ExternItemShape, decl.span);
                decl.body = None;
            }
            decl.attrs = attrs.clone();
            decl.extern_abi = Some(abi.clone());
            let span = self.join(item_start, self.last_span());
            let id = self.alloc_id();
            items.push(Item::new(id, span, attrs, visibility, ItemKind::Fn(decl)));
        }
        self.expect_punct(Punct::RBrace, "to close the extern block");
        if items.is_empty() {
            self.record(
                ParseError::ExternItemShape,
                self.join(start_span, self.last_span()),
            );
        }
        items
    }

    /// `type Name` inside an extern block: a C type whose layout stays
    /// opaque, declared as a field-less struct carrying
    /// [`gossamer_ast::FOREIGN_TYPE_ATTR`], which the checker keeps behind
    /// `ffi::Ptr`.
    fn parse_foreign_type(
        &mut self,
        item_start: gossamer_lex::Span,
        mut attrs: Attrs,
        visibility: Visibility,
    ) -> Item {
        self.bump(); // `type`
        let name = self.parse_ident_required("foreign type name");
        if !self.at_punct(Punct::RBrace) && !self.at_keyword(Keyword::Fn) {
            let generics_or_body = self.peek_span();
            if self.eat_punct(Punct::Semi) {
                // A trailing `;` separates items on one line.
            } else if !self.at_attribute_start()
                && !self.at_keyword(Keyword::Type)
                && !self.at_keyword(Keyword::Static)
                && !self.at_keyword(Keyword::Pub)
            {
                self.record(ParseError::ExternItemShape, generics_or_body);
                self.recover_to_item_start();
            }
        }
        attrs.outer.push(Attribute {
            path: gossamer_ast::PathExpr::single(gossamer_ast::FOREIGN_TYPE_ATTR),
            tokens: None,
        });
        let decl = StructDecl {
            name,
            generics: Generics::default(),
            where_clause: WhereClause::default(),
            body: StructBody::Unit,
            traits: Vec::new(),
            items: Vec::new(),
        };
        let span = self.join(item_start, self.last_span());
        let id = self.alloc_id();
        Item::new(id, span, attrs, visibility, ItemKind::Struct(decl))
    }

    /// `static [mut] NAME: T` inside an extern block: a C global, declared
    /// as a static carrying [`gossamer_ast::FOREIGN_STATIC_ATTR`] whose
    /// initializer is a placeholder; the program reaches it only through
    /// `ffi::addr_of`.
    fn parse_foreign_static(
        &mut self,
        item_start: gossamer_lex::Span,
        mut attrs: Attrs,
        visibility: Visibility,
    ) -> Item {
        self.bump(); // `static`
        let mutability = if self.eat_keyword(Keyword::Mut) {
            Mutability::Mutable
        } else {
            Mutability::Immutable
        };
        let name = self.parse_ident_required("foreign static name");
        self.expect_punct(Punct::Colon, "after the foreign static's name");
        let ty = self.parse_type();
        if self.at_punct(Punct::Eq) {
            self.record(ParseError::ExternItemShape, self.peek_span());
            self.bump();
            let _ = self.parse_expr();
        }
        self.eat_punct(Punct::Semi);
        let message = self.alloc_literal_expr(gossamer_ast::Literal::String(
            "a foreign static has no Gossamer value; reach it with `ffi::addr_of`".to_string(),
        ));
        let placeholder = self.expand_format_macro("panic", vec![message]);
        let span = self.join(item_start, self.last_span());
        let value = Expr::new(self.alloc_id(), span, placeholder);
        attrs.outer.push(Attribute {
            path: gossamer_ast::PathExpr::single(gossamer_ast::FOREIGN_STATIC_ATTR),
            tokens: None,
        });
        let decl = StaticDecl {
            mutability,
            name,
            ty,
            value,
        };
        let id = self.alloc_id();
        Item::new(id, span, attrs, visibility, ItemKind::Static(decl))
    }

    pub(crate) fn parse_item(&mut self) -> Item {
        let start_span = self.peek_span();
        let attrs = self.parse_attrs();
        let visibility = self.parse_visibility();
        self.parse_item_after(start_span, attrs, visibility)
    }

    /// The item whose attributes and visibility are already parsed.
    fn parse_item_after(
        &mut self,
        start_span: gossamer_lex::Span,
        mut attrs: Attrs,
        visibility: Visibility,
    ) -> Item {
        let synthesized = attrs.has_word("gos_synthesized");
        if synthesized {
            self.synthesized_depth = self.synthesized_depth.saturating_add(1);
        }
        let mut kind = self.parse_item_kind(visibility);
        if synthesized {
            self.synthesized_depth = self.synthesized_depth.saturating_sub(1);
        }
        if matches!(kind, ItemKind::Mod(_)) {
            attrs.inner.append(&mut self.module_inner_attrs);
        }
        // A function's attributes are its declaration's, wherever it sits:
        // a method and an extern-block function carry them the same way.
        if let ItemKind::Fn(decl) = &mut kind {
            decl.attrs = attrs.clone();
        }
        let end_span = self.last_span();
        let span = self.join(start_span, end_span);
        let id = self.alloc_id();
        Item::new(id, span, attrs, visibility, kind)
    }

    /// A declined type-like item (`macro_rules!`, `union`, `class`), reported
    /// at its keyword and parsed as a unit struct so the rest of the file
    /// still checks; `None` when the cursor is at none of them.
    fn parse_declined_type_item(&mut self) -> Option<ItemKind> {
        if self.at_contextual_word("macro_rules") && self.peek_nth_is_punct(1, Punct::Bang) {
            let span = self.peek_span();
            self.report_declined(crate::declined::USER_MACROS, span);
            self.bump();
            self.bump();
            let name = self.parse_ident_required("macro name");
            let (open, close) = if self.at_punct(Punct::LParen) {
                (Punct::LParen, Punct::RParen)
            } else if self.at_punct(Punct::LBracket) {
                (Punct::LBracket, Punct::RBracket)
            } else {
                (Punct::LBrace, Punct::RBrace)
            };
            if self.eat_punct(open) {
                self.recover_to_close(open, close);
            }
            return Some(ItemKind::Struct(StructDecl {
                name,
                generics: Generics::default(),
                where_clause: WhereClause::default(),
                body: StructBody::Unit,
                traits: Vec::new(),
                items: Vec::new(),
            }));
        }
        let declined_type = if self.at_contextual_word("union") {
            Some(crate::declined::UNIONS)
        } else if self.at_contextual_word("class") {
            Some(crate::declined::CLASSES)
        } else {
            None
        };
        if let Some(declined) = declined_type
            && matches!(self.peek_nth(1).kind, TokenKind::Ident)
        {
            let span = self.peek_span();
            self.report_declined(declined, span);
            self.bump();
            let name = self.parse_ident_required("type name");
            while !self.at_eof() && !self.at_punct(Punct::LBrace) {
                self.bump();
            }
            if self.eat_punct(Punct::LBrace) {
                self.recover_to_close(Punct::LBrace, Punct::RBrace);
            }
            return Some(ItemKind::Struct(StructDecl {
                name,
                generics: Generics::default(),
                where_clause: WhereClause::default(),
                body: StructBody::Unit,
                traits: Vec::new(),
                items: Vec::new(),
            }));
        }
        None
    }

    /// `extern "C" { ... }` and `unsafe extern "C" { ... }` - GP0016. The
    /// keyword is an item start to the recovery helper, so the whole form is
    /// consumed here, or recovery would return without advancing past it.
    fn parse_reserved_extern(&mut self) -> ItemKind {
        let span = self.peek_span();
        self.record(ParseError::ExternReserved, span);
        if self.eat_keyword(Keyword::Unsafe) {
            // consumed `unsafe` of `unsafe extern "C" ...`
        }
        self.bump(); // consume `extern`
        // optional ABI string: `"C"`, `"system"`, etc.
        if matches!(self.peek().kind, TokenKind::StringLit) {
            self.bump();
        }
        // skip braced body `{ ... }` when present
        if self.at_punct(Punct::LBrace) {
            self.bump(); // consume opening `{`
            let mut depth = 1u32;
            while !self.at_eof() && depth > 0 {
                if self.at_punct(Punct::LBrace) {
                    depth += 1;
                } else if self.at_punct(Punct::RBrace) {
                    depth -= 1;
                }
                self.bump();
            }
        }
        ItemKind::Mod(ModDecl {
            name: Ident::new("<extern-error>"),
            body: ModBody::External,
        })
    }

    fn parse_item_kind(&mut self, visibility: Visibility) -> ItemKind {
        // `async fn` and `gen fn` report the declined feature and parse the
        // function under it, so the rest of the file still checks.
        let declined_fn = if self.at_keyword(Keyword::Async) {
            Some(crate::declined::ASYNC)
        } else if self.at_contextual_word("gen") {
            Some(crate::declined::GENERATORS)
        } else {
            None
        };
        if let Some(declined) = declined_fn
            && matches!(self.peek_nth(1).kind, TokenKind::Keyword(Keyword::Fn))
        {
            let span = self.peek_span();
            self.report_declined(declined, span);
            self.bump();
        }
        if let Some(kind) = self.parse_declined_type_item() {
            return kind;
        }
        if self.at_keyword(Keyword::Unsafe)
            && matches!(
                self.peek_nth(1).kind,
                TokenKind::Keyword(Keyword::Impl | Keyword::Trait)
            )
        {
            let span = self.peek_span();
            self.bump();
            let span = self.through_trailing_space(span);
            self.record(ParseError::UnsafeGrantsNothing, span);
        }
        if self.at_keyword(Keyword::Fn) || self.at_keyword(Keyword::Unsafe) || self.at_comptime_fn()
        {
            let decl = self.parse_fn_decl(visibility);
            self.require_fn_body(&decl);
            return ItemKind::Fn(decl);
        }
        if self.at_keyword(Keyword::Struct) {
            return ItemKind::Struct(self.parse_struct_decl());
        }
        if self.at_keyword(Keyword::Enum) {
            return ItemKind::Enum(self.parse_enum_decl(false));
        }
        // `packed enum Name { .. }` stores its discriminant in the fewest
        // bits the variants need. `packed` is contextual, never reserved.
        if self.at_packed_enum() {
            self.bump();
            return ItemKind::Enum(self.parse_enum_decl(true));
        }
        if self.at_keyword(Keyword::Trait) {
            return ItemKind::Trait(self.parse_trait_decl());
        }
        if self.at_keyword(Keyword::Impl) {
            return ItemKind::Impl(self.parse_impl_decl());
        }
        if self.at_keyword(Keyword::Type) {
            return ItemKind::TypeAlias(self.parse_type_alias_decl(false));
        }
        // `newtype Name = Repr` declares a distinct type over the
        // representation. `newtype` is a contextual word, never reserved:
        // it opens the form only when a name and an `=` follow it.
        if self.at_contextual_newtype() {
            return ItemKind::TypeAlias(self.parse_type_alias_decl(true));
        }
        if self.at_keyword(Keyword::Const) {
            return ItemKind::Const(self.parse_const_decl());
        }
        if self.at_keyword(Keyword::Static) {
            return ItemKind::Static(self.parse_static_decl());
        }
        if self.at_keyword(Keyword::Mod) {
            return ItemKind::Mod(self.parse_mod_decl());
        }
        // `extern "C" { ... }` and `unsafe extern "C" { ... }` - GP0016.
        // The keyword is recognised as an item start by the recovery
        // helper, so we must handle it here to avoid the infinite loop
        // where recovery returns without advancing past `extern`.
        if self.at_keyword(Keyword::Extern)
            || (self.at_keyword(Keyword::Unsafe)
                && matches!(self.peek_nth(1).kind, TokenKind::Keyword(Keyword::Extern)))
        {
            return self.parse_reserved_extern();
        }
        // A file's imports precede its items, so a `use` here is a
        // placement error rather than an unrecognised construct: naming
        // `use` among the accepted continuations would contradict the
        // rejection.
        if self.at_keyword(Keyword::Use) {
            let span = self.peek_span();
            self.record(
                ParseError::unexpected_help(
                    "an item",
                    self.peek_text(),
                    "a file's `use` declarations come before its first item; move this import \
                     above them",
                ),
                span,
            );
        } else {
            self.record(
                ParseError::unexpected(
                    "one of `fn`, `struct`, `enum`, `trait`, `impl`, `const`, `static`, `type`, \
                     `use`, or `mod`",
                    self.peek_text(),
                ),
                self.peek_span(),
            );
        }
        // Force progress past the bad token before re-syncing - otherwise
        // a token that is *itself* an item-start keyword (e.g. a stray
        // `use` after the first item) traps `recover_to_item_start` in a
        // no-op and the caller's progress check loops forever.
        if !self.at_eof() {
            self.bump();
        }
        self.recover_to_item_start();
        ItemKind::Mod(ModDecl {
            name: Ident::new("<error>"),
            body: ModBody::External,
        })
    }

    /// Parses the outer attribute list preceding an item.
    pub(crate) fn parse_attrs(&mut self) -> Attrs {
        let mut outer = Vec::new();
        while self.at_attribute_start() {
            let span = self.peek_span();
            if let Some(attribute) = self.parse_attribute() {
                if attribute.path.segments.last().is_some_and(|segment| {
                    matches!(
                        segment.name.name.as_str(),
                        "proc_macro" | "proc_macro_derive" | "proc_macro_attribute"
                    )
                }) {
                    self.report_declined(crate::declined::PROC_MACROS, span);
                }
                outer.push(attribute);
            } else {
                break;
            }
        }
        Attrs {
            outer,
            inner: Vec::new(),
        }
    }

    /// Parses the leading run of file-level `#![..]` attributes. These
    /// belong to the file rather than to the item that happens to follow
    /// them, so they are consumed before any item is parsed.
    pub(crate) fn parse_file_attrs(&mut self) -> Attrs {
        let mut inner = Vec::new();
        while self.at_inner_attribute_start() {
            match self.parse_attribute() {
                Some(attribute) => inner.push(attribute),
                None => break,
            }
        }
        Attrs {
            outer: Vec::new(),
            inner,
        }
    }

    /// Whether the cursor is at `#![`, the file- and item-level inner form.
    pub(crate) fn at_inner_attribute_start(&self) -> bool {
        self.at_punct(Punct::Hash)
            && matches!(self.peek_nth(1).kind, TokenKind::Punct(Punct::Bang))
            && matches!(self.peek_nth(2).kind, TokenKind::Punct(Punct::LBracket))
    }

    /// Whether the cursor is at `#[` or `#![`, the only shapes that open an
    /// attribute. `#` also begins the `#[..]` Vec and `#{..}` Set literals,
    /// so the following token decides which construct this is.
    pub(crate) fn at_attribute_start(&self) -> bool {
        if !self.at_punct(Punct::Hash) {
            return false;
        }
        match self.peek_nth(1).kind {
            TokenKind::Punct(Punct::LBracket) => true,
            TokenKind::Punct(Punct::Bang) => {
                matches!(self.peek_nth(2).kind, TokenKind::Punct(Punct::LBracket))
            }
            _ => false,
        }
    }

    fn parse_attribute(&mut self) -> Option<Attribute> {
        if !self.eat_punct(Punct::Hash) {
            return None;
        }
        let _inner = self.eat_punct(Punct::Bang);
        if !self.eat_punct(Punct::LBracket) {
            self.record(ParseError::MalformedAttribute, self.peek_span());
            return None;
        }
        let path = self.parse_path_expr();
        let tokens = if self.at_punct(Punct::LParen) {
            self.bump();
            let body = self.collect_delimited_tokens_public(Punct::LParen, Punct::RParen);
            self.expect_punct(Punct::RParen, "to close attribute arguments");
            Some(body)
        } else if self.at_punct(Punct::Eq) {
            self.bump();
            let rest = self.collect_until_rbracket();
            Some(format!("= {rest}"))
        } else {
            None
        };
        self.expect_punct(Punct::RBracket, "to close attribute");
        Some(Attribute { path, tokens })
    }

    fn collect_delimited_tokens_public(&mut self, open: Punct, close: Punct) -> String {
        self.collect_delimited_tokens_in_attr(open, close)
    }

    fn collect_delimited_tokens_in_attr(&mut self, open: Punct, close: Punct) -> String {
        let mut depth = 1u32;
        let mut output = String::new();
        while !self.at_eof() {
            let token = self.peek();
            match token.kind {
                TokenKind::Punct(found) if found == open => {
                    depth += 1;
                    output.push_str(self.slice(token.span));
                    output.push(' ');
                    self.bump();
                }
                TokenKind::Punct(found) if found == close => {
                    depth -= 1;
                    if depth == 0 {
                        return output.trim_end().to_string();
                    }
                    output.push_str(self.slice(token.span));
                    output.push(' ');
                    self.bump();
                }
                _ => {
                    output.push_str(self.slice(token.span));
                    output.push(' ');
                    self.bump();
                }
            }
        }
        output.trim_end().to_string()
    }

    fn collect_until_rbracket(&mut self) -> String {
        let mut output = String::new();
        while !self.at_eof() && !self.at_punct(Punct::RBracket) {
            let token = self.peek();
            output.push_str(self.slice(token.span));
            output.push(' ');
            self.bump();
        }
        output.trim_end().to_string()
    }

    fn parse_fn_decl(&mut self, visibility: Visibility) -> FnDecl {
        let start = self.peek_span();
        let is_comptime = self.eat_contextual_word("comptime");
        let unsafe_span = self.peek_span();
        let is_unsafe = self.eat_keyword(Keyword::Unsafe);
        if is_unsafe {
            let span = self.through_trailing_space(unsafe_span);
            self.record(ParseError::UnsafeGrantsNothing, span);
        }
        self.expect_keyword(Keyword::Fn, "to start function declaration");
        let name_span = self.peek_span();
        let name = self.parse_ident_required("function name");
        // A wrapper the autoderive stage splices in carries no source
        // position an author could edit, so its spelling is not reported.
        let synthesized_fn = name.name.starts_with("__gos_");
        if synthesized_fn {
            self.synthesized_depth = self.synthesized_depth.saturating_add(1);
        }
        // Both rendering contracts declare one method answering a `String`,
        // so both are written `fn fmt`; the `impl` header is what decides
        // which of the two channels a value reaches.
        if name.name == "to_string" && self.impl_trait_name.as_deref() == Some("Display") {
            self.record(ParseError::DisplayContractMethod, name_span);
        }
        let generics = self.parse_generics();
        self.expect_punct(Punct::LParen, "to open the parameter list");
        let params = self.parse_fn_params();
        if !self.expect_punct(Punct::RParen, "to close the parameter list") {
            self.recover_to_close(Punct::LParen, Punct::RParen);
        }
        let ret = if self.eat_punct(Punct::Arrow) {
            Some(self.parse_type())
        } else {
            None
        };
        let where_clause = self.parse_where_clause();
        let body = if self.at_punct(Punct::LBrace) {
            let open = self.peek_span();
            self.bump();
            let block = self.parse_block_body();
            let span = self.join(open, self.last_span());
            let id = self.alloc_id();
            Some(Box::new(Expr::new(id, span, ExprKind::Block(block))))
        } else {
            self.eat_punct(Punct::Semi);
            None
        };
        if synthesized_fn {
            self.synthesized_depth = self.synthesized_depth.saturating_sub(1);
        }
        FnDecl {
            attrs: Attrs::default(),
            span: start.join(self.last_span()),
            is_unsafe,
            is_comptime,
            visibility,
            name,
            generics,
            params,
            ret,
            where_clause,
            body,
            extern_abi: None,
        }
    }

    fn parse_fn_params(&mut self) -> Vec<FnParam> {
        let mut params = Vec::new();
        if self.at_receiver_start() {
            if let Some(receiver) = self.parse_receiver() {
                params.push(FnParam::Receiver(receiver));
                if !self.eat_list_separator() {
                    return params;
                }
            }
        }
        while !self.at_punct(Punct::RParen) && !self.at_eof() {
            let before_param = self.tokens.checkpoint();
            // `comptime x: T` marks the parameter; a parameter simply
            // named `comptime` is the same word followed by its `:`.
            let is_comptime =
                self.at_contextual_word("comptime") && !self.peek_nth_is_punct(1, Punct::Colon);
            if is_comptime {
                self.bump();
            }
            let pattern = self.parse_pattern_no_or();
            if !self.expect_punct(Punct::Colon, "after the parameter pattern") {
                break;
            }
            let amp = self.peek_span();
            let ty = self.parse_type();
            let ty = self.strip_shared_parameter_reference(ty, amp);
            // `A | B` names a union type, which the language declines; each
            // alternative after the first is reported and dropped.
            while self.at_punct(Punct::Pipe) {
                let span = self.peek_span();
                self.report_declined(crate::declined::UNIONS, span);
                self.bump();
                let _ = self.parse_type();
            }
            let default = if self.eat_punct(Punct::Eq) {
                Some(Box::new(self.parse_expr_no_assign()))
            } else {
                None
            };
            params.push(FnParam::Typed {
                pattern,
                ty,
                is_comptime,
                default,
            });
            if self.tokens.checkpoint() == before_param {
                self.bump();
                continue;
            }
            if !self.eat_list_separator() {
                break;
            }
        }
        params
    }

    fn at_receiver_start(&self) -> bool {
        if self.at_keyword(Keyword::SelfLower) {
            return true;
        }
        if self.at_punct(Punct::Amp) {
            let after = self.peek_nth(1);
            if matches!(after.kind, TokenKind::Keyword(Keyword::SelfLower)) {
                return true;
            }
            if matches!(after.kind, TokenKind::Keyword(Keyword::Mut))
                && matches!(
                    self.peek_nth(2).kind,
                    TokenKind::Keyword(Keyword::SelfLower)
                )
            {
                return true;
            }
        }
        false
    }

    fn parse_receiver(&mut self) -> Option<Receiver> {
        if self.eat_keyword(Keyword::SelfLower) {
            return Some(Receiver::Owned);
        }
        if self.eat_punct(Punct::Amp) {
            let mutability = self.eat_keyword(Keyword::Mut);
            // `at_receiver_start` gates this path on a `self` following the
            // `&` or `&mut`, so the keyword is present.
            self.eat_keyword(Keyword::SelfLower);
            return Some(if mutability {
                Receiver::RefMut
            } else {
                Receiver::RefShared
            });
        }
        None
    }

    fn parse_struct_decl(&mut self) -> StructDecl {
        self.bump();
        let name = self.parse_ident_required("struct name");
        let generics = self.parse_generics();
        // A tuple struct's fields come before its traits and body:
        // `struct Pair(i64, i64): Display { .. }`.
        let tuple = self
            .at_punct(Punct::LParen)
            .then(|| self.parse_tuple_fields("to close tuple struct body"));
        let traits = self.parse_type_traits();
        let where_clause = self.parse_where_clause();
        let (body, items) = match tuple {
            Some(fields) => {
                let items = if self.at_punct(Punct::LBrace) {
                    self.bump();
                    self.parse_type_body_items("to close struct body")
                } else {
                    self.eat_punct(Punct::Semi);
                    Vec::new()
                };
                (StructBody::Tuple(fields), items)
            }
            None => self.parse_struct_body(),
        };
        StructDecl {
            name,
            generics,
            where_clause,
            body,
            traits,
            items,
        }
    }

    /// The traits a type lists after its name (`: Bench + Display`), which
    /// the functions in its body implement.
    fn parse_type_traits(&mut self) -> Vec<gossamer_ast::TraitBound> {
        if self.eat_punct(Punct::Colon) {
            self.parse_trait_bound_list()
        } else {
            Vec::new()
        }
    }

    /// The functions, associated types, and constants of a type body, up to
    /// and including its closing brace.
    fn parse_type_body_items(&mut self, close: &'static str) -> Vec<ImplItem> {
        let mut items = Vec::new();
        while !self.at_punct(Punct::RBrace) && !self.at_eof() && !at_foreign_item_keyword(self) {
            let before = self.tokens.checkpoint();
            items.push(self.parse_impl_item());
            if self.tokens.checkpoint() == before {
                self.bump();
            }
        }
        self.expect_punct(Punct::RBrace, close);
        items
    }

    /// Whether the cursor, past any attributes and visibility, starts a
    /// function, associated type, or constant rather than a field.
    fn at_type_body_item(&mut self) -> bool {
        let mark = self.tokens.checkpoint();
        let _ = self.parse_attrs();
        let _ = self.parse_visibility();
        let item = matches!(
            self.peek().kind,
            TokenKind::Keyword(Keyword::Fn | Keyword::Type | Keyword::Const | Keyword::Unsafe)
        ) || ((self.at_contextual_word("default")
            || self.at_contextual_word("comptime"))
            && matches!(self.peek_nth(1).kind, TokenKind::Keyword(Keyword::Fn)));
        self.tokens.rewind(mark);
        item
    }

    fn parse_tuple_fields(&mut self, close: &'static str) -> Vec<TupleField> {
        self.bump();
        let mut fields = Vec::new();
        while !self.at_punct(Punct::RParen) && !self.at_eof() {
            let before_field = self.tokens.checkpoint();
            let attrs = self.parse_attrs();
            let visibility = self.parse_visibility();
            let ty = self.parse_type();
            fields.push(TupleField {
                attrs,
                visibility,
                ty,
            });
            if self.tokens.checkpoint() == before_field {
                self.bump();
                continue;
            }
            if !self.eat_list_separator() {
                break;
            }
        }
        self.expect_punct(Punct::RParen, close);
        fields
    }

    /// A field's `= expr` default, when one follows its type.
    fn parse_field_default(&mut self) -> Option<Box<Expr>> {
        self.eat_punct(Punct::Eq)
            .then(|| Box::new(self.parse_expr_no_assign()))
    }

    /// A named struct's braced body (its fields, then any functions,
    /// associated types, and constants), or a unit struct's `;`.
    fn parse_struct_body(&mut self) -> (StructBody, Vec<ImplItem>) {
        if self.eat_punct(Punct::LBrace) {
            let fields = self.parse_named_fields();
            let items = self.parse_type_body_items("to close struct body");
            return (StructBody::Named(fields), items);
        }
        self.eat_punct(Punct::Semi);
        (StructBody::Unit, Vec::new())
    }

    /// The named fields of a braced body, up to its first function,
    /// associated type, or constant, or its closing brace.
    fn parse_named_fields(&mut self) -> Vec<StructField> {
        let mut fields = Vec::new();
        // An item keyword ends the field list: the `}` is missing, and
        // reading the next item as a field would report every one of
        // its tokens instead of the one absent brace.
        while !self.at_punct(Punct::RBrace)
            && !self.at_eof()
            && !at_foreign_item_keyword(self)
            && !self.at_type_body_item()
        {
            let before_field = self.tokens.checkpoint();
            let attrs = self.parse_attrs();
            let visibility = self.parse_visibility();
            let name = self.parse_ident_required("field name");
            self.expect_punct(Punct::Colon, "after field name");
            let ty = self.parse_type();
            let default = self.parse_field_default();
            fields.push(StructField {
                attrs,
                visibility,
                name,
                ty,
                default,
            });
            if self.tokens.checkpoint() == before_field {
                self.bump();
                continue;
            }
            if !self.eat_list_separator() {
                break;
            }
        }
        fields
    }

    fn parse_enum_decl(&mut self, packed: bool) -> EnumDecl {
        self.bump();
        let name = self.parse_ident_required("enum name");
        let generics = self.parse_generics();
        // `enum Name : uN { .. }` names the width the discriminant is stored
        // in. It sits before the where clause, where a reader looks for the
        // type's own shape rather than its bounds. The traits the enum lists
        // follow the width, or take its place: `enum Shape: Area { .. }`.
        let mut declared_bits = None;
        let mut traits = Vec::new();
        if self.eat_punct(Punct::Colon) {
            if self.at_enum_repr_width() {
                declared_bits = self.parse_enum_repr_width();
                if self.eat_punct(Punct::Plus) {
                    traits = self.parse_trait_bound_list();
                }
            } else {
                traits = self.parse_trait_bound_list();
            }
        }
        let repr = gossamer_ast::EnumRepr {
            packed,
            declared_bits,
        };
        let where_clause = self.parse_where_clause();
        if !self.expect_punct(Punct::LBrace, "to open enum body") {
            return empty_enum_decl(name, generics, where_clause, repr);
        }
        let mut variants = Vec::new();
        while !self.at_punct(Punct::RBrace) && !self.at_eof() && !self.at_type_body_item() {
            let before_variant = self.tokens.checkpoint();
            let attrs = self.parse_attrs();
            let variant_name = self.parse_ident_required("variant name");
            let body = if self.eat_punct(Punct::LBrace) {
                let fields = self.parse_named_fields();
                self.expect_punct(Punct::RBrace, "to close variant body");
                StructBody::Named(fields)
            } else if self.at_punct(Punct::LParen) {
                StructBody::Tuple(self.parse_tuple_fields("to close variant body"))
            } else {
                StructBody::Unit
            };
            let discriminant = if self.eat_punct(Punct::Eq) {
                Some(self.parse_expr_no_assign())
            } else {
                None
            };
            variants.push(EnumVariant {
                attrs,
                name: variant_name,
                body,
                discriminant,
            });
            if self.tokens.checkpoint() == before_variant {
                self.bump();
                continue;
            }
            if !self.eat_list_separator() {
                break;
            }
        }
        let items = self.parse_type_body_items("to close enum body");
        EnumDecl {
            name,
            generics,
            where_clause,
            variants,
            repr,
            traits,
            items,
        }
    }

    /// Whether the cursor sits on an unsigned width (`u8`) naming how an
    /// enum's discriminant is stored, rather than a trait the enum lists.
    fn at_enum_repr_width(&self) -> bool {
        let token = self.peek();
        matches!(token.kind, TokenKind::Ident)
            && self
                .slice(token.span)
                .strip_prefix('u')
                .is_some_and(|digits| {
                    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
                })
    }

    /// Parses the `uN` of an `enum Name : uN` representation, in bits.
    ///
    /// Only an unsigned width names a discriminant store: a discriminant is
    /// a count, never a negative number.
    fn parse_enum_repr_width(&mut self) -> Option<u32> {
        let span = self.peek_span();
        let text = self.slice(span).to_string();
        let bits = text
            .strip_prefix('u')
            .and_then(|digits| digits.parse::<u32>().ok())
            .filter(|bits| (1..=64).contains(bits));
        if bits.is_none() {
            self.record(
                ParseError::EnumReprWidth {
                    written: text.clone(),
                },
                span,
            );
        }
        if matches!(self.peek().kind, TokenKind::Ident) {
            self.bump();
        }
        bits
    }

    /// Whether the cursor sits on the `packed` of `packed enum`.
    fn at_packed_enum(&self) -> bool {
        let token = self.peek();
        matches!(token.kind, TokenKind::Ident)
            && self.slice(token.span) == "packed"
            && matches!(self.peek_nth(1).kind, TokenKind::Keyword(Keyword::Enum))
    }

    fn parse_trait_decl(&mut self) -> TraitDecl {
        self.bump();
        let name = self.parse_ident_required("trait name");
        let generics = self.parse_generics();
        let supertraits = if self.eat_punct(Punct::Colon) {
            self.parse_trait_bound_list()
        } else {
            Vec::new()
        };
        let where_clause = self.parse_where_clause();
        if !self.expect_punct(Punct::LBrace, "to open trait body") {
            return TraitDecl {
                name,
                generics,
                supertraits,
                where_clause,
                items: Vec::new(),
            };
        }
        let mut items = Vec::new();
        while !self.at_punct(Punct::RBrace) && !self.at_eof() {
            let attrs = self.parse_attrs();
            if self.eat_keyword(Keyword::Type) {
                let name = self.parse_ident_required("associated type name");
                if self.at_punct(Punct::Lt) {
                    let span = self.peek_span();
                    self.report_declined(crate::declined::GENERIC_ASSOCIATED_TYPES, span);
                    self.bump();
                    self.recover_to_close_angle();
                }
                let bounds = if self.eat_punct(Punct::Colon) {
                    self.parse_trait_bound_list()
                } else {
                    Vec::new()
                };
                let default = if self.eat_punct(Punct::Eq) {
                    Some(self.parse_type())
                } else {
                    None
                };
                self.eat_punct(Punct::Semi);
                items.push(TraitItem::Type {
                    attrs,
                    name,
                    bounds,
                    default,
                });
                continue;
            }
            if self.eat_keyword(Keyword::Const) {
                let name = self.parse_ident_required("associated constant name");
                self.expect_punct(Punct::Colon, "after associated constant name");
                let ty = self.parse_type();
                let default = if self.eat_punct(Punct::Eq) {
                    Some(self.parse_expr())
                } else {
                    None
                };
                self.eat_punct(Punct::Semi);
                items.push(TraitItem::Const {
                    attrs,
                    name,
                    ty,
                    default,
                });
                continue;
            }
            let mut decl = self.parse_fn_decl(Visibility::Public);
            decl.attrs = attrs;
            items.push(TraitItem::Fn(decl));
        }
        self.expect_punct(Punct::RBrace, "to close trait body");
        TraitDecl {
            name,
            generics,
            supertraits,
            where_clause,
            items,
        }
    }

    fn parse_impl_decl(&mut self) -> ImplDecl {
        self.bump();
        let generics = self.parse_generics();
        let first_type = self.parse_type();
        let (trait_ref, self_ty) = if self.eat_keyword(Keyword::For) {
            let self_ty = self.parse_type();
            let bound = match first_type.kind {
                gossamer_ast::TypeKind::Path(path) => TraitBound::new(path),
                _ => TraitBound::new(TypePath {
                    segments: vec![TypePathSegment::new("<error>")],
                }),
            };
            (Some(bound), self_ty)
        } else {
            (None, first_type)
        };
        let where_clause = self.parse_where_clause();
        if !self.expect_punct(Punct::LBrace, "to open impl body") {
            return ImplDecl {
                generics,
                trait_ref,
                self_ty,
                where_clause,
                items: Vec::new(),
            };
        }
        let mut items = Vec::new();
        let outer_trait = self.impl_trait_name.replace(
            trait_ref
                .as_ref()
                .and_then(|bound| bound.path.segments.last())
                .map(|segment| segment.name.name.clone())
                .unwrap_or_default(),
        );
        while !self.at_punct(Punct::RBrace) && !self.at_eof() {
            items.push(self.parse_impl_item());
        }
        self.impl_trait_name = outer_trait;
        self.expect_punct(Punct::RBrace, "to close impl body");
        ImplDecl {
            generics,
            trait_ref,
            self_ty,
            where_clause,
            items,
        }
    }

    fn parse_impl_item(&mut self) -> ImplItem {
        let attrs = self.parse_attrs();
        let visibility = self.parse_visibility();
        if self.at_contextual_word("default")
            && matches!(self.peek_nth(1).kind, TokenKind::Keyword(Keyword::Fn))
        {
            let span = self.peek_span();
            self.report_declined(crate::declined::SPECIALIZATION, span);
            self.bump();
        }
        if self.eat_keyword(Keyword::Type) {
            let name = self.parse_ident_required("associated type name");
            self.expect_punct(Punct::Eq, "after the associated type name");
            let ty = self.parse_type();
            self.eat_punct(Punct::Semi);
            return ImplItem::Type { attrs, name, ty };
        }
        if self.eat_keyword(Keyword::Const) {
            let name = self.parse_ident_required("associated constant name");
            self.expect_punct(Punct::Colon, "after associated constant name");
            let ty = self.parse_type();
            self.expect_punct(Punct::Eq, "after the associated constant's type");
            let value = self.parse_expr();
            self.eat_punct(Punct::Semi);
            return ImplItem::Const {
                attrs,
                name,
                ty,
                value,
            };
        }
        let mut decl = self.parse_fn_decl(visibility);
        self.require_fn_body(&decl);
        decl.attrs = attrs;
        ImplItem::Fn(decl)
    }

    /// Reports a free function or a method declared with no body; only a
    /// trait's required method and an `extern` function have none.
    fn require_fn_body(&mut self, decl: &FnDecl) {
        if decl.body.is_none() {
            self.record(
                ParseError::FnWithoutBody {
                    name: decl.name.name.clone(),
                },
                decl.span,
            );
        }
    }

    /// Drops the `&` of a shared reference in parameter position, which
    /// names no choice a caller has: an argument is passed without copying
    /// and a callee cannot write to the caller's variable through it. A
    /// sequence view is written `[T]` and carries the shared reference
    /// internally, which is the one shape every pass below the parser
    /// reads a view through. `amp` is the span of the `&`, so the fix
    /// deletes exactly that.
    pub(crate) fn strip_shared_parameter_reference(
        &mut self,
        ty: gossamer_ast::Type,
        amp: gossamer_lex::Span,
    ) -> gossamer_ast::Type {
        use gossamer_ast::TypeKind;
        // `[T]` is the unsized view a parameter names directly. It carries
        // the shared reference internally, which is the one shape every
        // pass below the parser reads a sequence view through.
        if matches!(ty.kind, TypeKind::Slice(_)) {
            let id = ty.id;
            let span = ty.span;
            return gossamer_ast::Type::new(
                id,
                span,
                TypeKind::Ref {
                    mutability: Mutability::Immutable,
                    inner: Box::new(ty),
                },
            );
        }
        let TypeKind::Ref {
            mutability: Mutability::Immutable,
            inner,
        } = ty.kind
        else {
            return ty;
        };
        if !self.in_synthesized_item() {
            self.record(ParseError::SharedReferenceParameter, amp);
        }
        if matches!(inner.kind, TypeKind::Slice(_)) {
            return gossamer_ast::Type::new(
                ty.id,
                ty.span,
                TypeKind::Ref {
                    mutability: Mutability::Immutable,
                    inner,
                },
            );
        }
        *inner
    }

    /// Whether the cursor sits on the `comptime` of a `comptime fn`
    /// declaration. The word is contextual, so it opens an item only
    /// when a function declaration follows.
    fn at_comptime_fn(&self) -> bool {
        self.at_contextual_word("comptime")
            && matches!(
                self.peek_nth(1).kind,
                TokenKind::Keyword(Keyword::Fn | Keyword::Unsafe)
            )
    }

    /// Whether the cursor sits on the `newtype` of `newtype Name = Repr`.
    fn at_contextual_newtype(&self) -> bool {
        let token = self.peek();
        matches!(token.kind, TokenKind::Ident)
            && self.slice(token.span) == "newtype"
            && matches!(self.peek_nth(1).kind, TokenKind::Ident)
    }

    fn parse_type_alias_decl(&mut self, newtype: bool) -> TypeAliasDecl {
        let keyword = self.peek_span();
        self.bump();
        let name = self.parse_ident_required("type alias name");
        let generics = self.parse_generics();
        self.expect_punct(Punct::Eq, "after the alias name");
        // `type X = new T` was the old opaque spelling. `new` reads as
        // allocation to a reader arriving from any other language, and the
        // concept has a standard name, so `newtype X = T` replaces it.
        let mut nominal = newtype;
        if self.at_contextual_new_before_type() {
            let new_span = self.peek_span();
            self.bump();
            // The rewrite covers `type` through `new`, keeping the name and
            // generics as written between them, so applying it leaves
            // `newtype X = T` and never the transparent `type X = T`.
            let between = self
                .slice(Span::new(keyword.file, keyword.end, new_span.start))
                .trim_end();
            let rewrite = if newtype {
                format!("{}{between}", self.slice(keyword))
            } else {
                format!("newtype{between}")
            };
            self.record(
                ParseError::OpaqueAliasSpelling { rewrite },
                Span::new(keyword.file, keyword.start, new_span.end),
            );
            nominal = true;
        }
        let ty = self.parse_type();
        self.eat_punct(Punct::Semi);
        TypeAliasDecl {
            name,
            generics,
            ty,
            nominal,
        }
    }

    /// Whether the cursor sits on the `new` of `type X = new T`.
    ///
    /// Requires a following token that can begin a type, so a transparent
    /// alias of a type actually named `new` keeps its meaning.
    fn at_contextual_new_before_type(&self) -> bool {
        let token = self.peek();
        if !matches!(token.kind, TokenKind::Ident) || self.slice(token.span) != "new" {
            return false;
        }
        matches!(
            self.peek_nth(1).kind,
            TokenKind::Ident
                | TokenKind::Keyword(Keyword::Fn | Keyword::SelfUpper)
                | TokenKind::Punct(Punct::Amp | Punct::Bang | Punct::LBracket | Punct::LParen)
        )
    }

    fn parse_const_decl(&mut self) -> ConstDecl {
        self.bump();
        let name_span = self.peek_span();
        let name = self.parse_ident_required("constant name");
        if let Some((ty, value)) = self.recover_missing_item_type("constant", &name, name_span) {
            return ConstDecl { name, ty, value };
        }
        self.expect_punct(Punct::Colon, "after constant name");
        let ty = self.parse_type();
        self.expect_punct(Punct::Eq, "before the constant's value");
        let value = self.parse_expr();
        self.eat_punct(Punct::Semi);
        ConstDecl { name, ty, value }
    }

    /// Recovers from `const NAME = value` / `static NAME = value`, where the
    /// mandatory type annotation is absent.
    ///
    /// Returns `None` when the annotation is present, leaving the cursor
    /// untouched for the normal path. Otherwise consumes through the
    /// initialiser and reports one diagnostic naming the type to write,
    /// taken from the initialiser when it is a literal. The recovered type is
    /// `Infer` so later passes see no name to resolve.
    fn recover_missing_item_type(
        &mut self,
        kind: &'static str,
        name: &Ident,
        name_span: gossamer_lex::Span,
    ) -> Option<(gossamer_ast::Type, Expr)> {
        if !self.at_punct(Punct::Eq) {
            return None;
        }
        self.bump();
        let value = self.parse_expr();
        self.eat_punct(Punct::Semi);
        // A name the parser had to invent was already reported; naming it
        // back to the user, or offering it as an edit, would put a spelling
        // into their source that never appeared in it.
        if !name.is_error() {
            self.record(
                ParseError::MissingItemType {
                    kind,
                    name: name.name.clone(),
                    inferred: literal_type_name(&value),
                },
                name_span,
            );
        }
        let id = self.alloc_id();
        let ty = gossamer_ast::Type::new(id, name_span, gossamer_ast::TypeKind::Infer);
        Some((ty, value))
    }

    fn parse_static_decl(&mut self) -> StaticDecl {
        self.bump();
        let mutability = if self.eat_keyword(Keyword::Mut) {
            Mutability::Mutable
        } else {
            Mutability::Immutable
        };
        let name_span = self.peek_span();
        let name = self.parse_ident_required("static name");
        if let Some((ty, value)) = self.recover_missing_item_type("static", &name, name_span) {
            return StaticDecl {
                mutability,
                name,
                ty,
                value,
            };
        }
        self.expect_punct(Punct::Colon, "after static name");
        let ty = self.parse_type();
        self.expect_punct(Punct::Eq, "before the static's initial value");
        let value = self.parse_expr();
        self.eat_punct(Punct::Semi);
        StaticDecl {
            mutability,
            name,
            ty,
            value,
        }
    }

    fn parse_mod_decl(&mut self) -> ModDecl {
        self.bump();
        let name = self.parse_ident_required("module name");
        // A statement ends at its newline here, so the module a file declares
        // is `mod name`. The trailing `;` is the one place the old grammar
        // asked for a terminator, and it reports with the rewrite that drops
        // it rather than parsing as a statement separator would.
        if self.at_punct(Punct::Semi) {
            let span = self.peek_span();
            self.bump();
            self.record(ParseError::ModDeclSemicolon, span);
            return ModDecl {
                name,
                body: ModBody::External,
            };
        }
        if !self.at_punct(Punct::LBrace) {
            return ModDecl {
                name,
                body: ModBody::External,
            };
        }
        self.bump();
        self.mod_stack.push(name.name.clone());
        // `#![..]` first in the body applies to the module, as the same
        // attributes first in a file apply to the file; a sibling file's
        // module is its file's body.
        let inner = self.parse_file_attrs().inner;
        let mut items = Vec::new();
        while !self.at_punct(Punct::RBrace) && !self.at_eof() {
            let before = self.checkpoint_public();
            if self.at_keyword(Keyword::Use) {
                // Hoist the `use` decl into the side channel so
                // [`parse_source_file`] adds it to the source file's
                // top-level imports. Without this, `use
                // std::encoding::json` inside `mod chat { ... }`
                // (the auto-bundled sibling shape) silently
                // disappears and `json::Value` references inside
                // the module fail to resolve.
                let use_decls = self.parse_use_decls();
                self.hoisted_uses.extend(use_decls);
                continue;
            }
            if self.at_attributed_use() {
                let use_decls = self.parse_attributed_use();
                self.hoisted_uses.extend(use_decls);
                continue;
            }
            if !crate::recovery::is_item_start(self) {
                // A module body holds items only; a bare statement here is
                // the misplaced-top-level-code case (a bundled sibling or
                // library module is not the entry file's implicit `fn main`).
                self.record(ParseError::StatementOutsideEntry, self.peek_span());
                self.bump();
                self.recover_to_item_start();
                continue;
            }
            items.extend(self.parse_item_group());
            if self.checkpoint_public() == before {
                self.bump();
            }
        }
        self.expect_punct(Punct::RBrace, "to close inline module");
        self.mod_stack.pop();
        self.module_inner_attrs = inner;
        ModDecl {
            name,
            body: ModBody::Inline(items),
        }
    }

    fn parse_ident_required(&mut self, context: &str) -> Ident {
        let span = self.peek_span();
        if matches!(self.peek().kind, TokenKind::Ident) {
            self.bump();
            return Ident::new(self.slice(span));
        }
        self.record(ParseError::unexpected(context, self.peek_text()), span);
        Ident::new("<error>")
    }
}

/// `true` on a keyword that can only introduce an item. A struct field
/// may be prefixed with `pub`, so visibility alone does not qualify.
/// An item keyword that cannot begin a type body's function, associated
/// type, or constant, so it ends a body whose `}` is missing.
fn at_foreign_item_keyword(parser: &Parser<'_>) -> bool {
    matches!(
        parser.peek().kind,
        TokenKind::Keyword(
            Keyword::Struct
                | Keyword::Enum
                | Keyword::Trait
                | Keyword::Impl
                | Keyword::Static
                | Keyword::Mod
                | Keyword::Use
        )
    )
}
