//! AST discovery of mutation sites.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::{Context, Result};
use proc_macro2::{Span, TokenStream, TokenTree};
use syn::ext::IdentExt;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};

use crate::plan::CmpOp;

use super::body_values::{
    Names, body_values_with_errors, can_probe_extended, does_nothing_else, may_bypass_result_probe,
    tokens_of,
};
use super::cfg::{
    infer_bit_value_type, is_assign_op, is_prim_type_name, is_skipped, is_test_only,
    parse_local_bit_type,
};
use super::fixed;
use super::model::{
    ArithOp, ArmGuard, BitCountOp, Discovery, EndianOp, Fixed, LiteralSide, LocalBitType, NO_ID,
    RangeIndex, RangeIndexMode, RoundingOp, SaturatingOp, Site, SiteKind, TestModule, TrimOp,
};

/// Finds the sites in one source file, numbering them from `first_id`.
pub fn discover(source: &str, first_id: u32) -> Result<Discovery> {
    discover_with_errors(source, first_id, &[])
}

pub(crate) fn discover_with_errors(
    source: &str,
    first_id: u32,
    error_values: &[&str],
) -> Result<Discovery> {
    let file = parse_source(source)?;
    Ok(discover_parsed(source, &file, first_id, error_values))
}

pub(crate) fn parse_source(source: &str) -> Result<syn::File> {
    // The parser drops a byte order mark and a `#!` line before it numbers bytes, so its
    // offsets would not be offsets into `source`.
    if source.starts_with('\u{feff}') || (source.starts_with("#!") && !source.starts_with("#![")) {
        anyhow::bail!("starts with a byte order mark or a `#!` line");
    }
    syn::parse_file(source).context("not parseable as a Rust source file")
}

pub(crate) fn discover_parsed(
    source: &str,
    file: &syn::File,
    first_id: u32,
    error_values: &[&str],
) -> Discovery {
    // A macro defined here under the name of a standard one (`macro_rules! vec`) can do
    // anything with its arguments.
    let local_macros = file
        .items
        .iter()
        .filter_map(|item| match item {
            syn::Item::Macro(m) => m.ident.as_ref().map(|i| i.to_string()),
            _ => None,
        })
        .collect();
    let shadowed_prims = collect_shadowed_prim_types(file);
    let allocators = Allocators::of(file);
    let has_allocator = allocators.any_in(file);
    let mut finder = Finder {
        source,
        next_id: first_id,
        found: Discovery::default(),
        local_macros,
        const_depth: 0,
        allocator_depth: 0,
        in_loop: false,
        loop_allows_unit_break: false,
        error_values,
        for_ranges: std::collections::HashSet::new(),
        indexed_ranges: std::collections::HashSet::new(),
        probed_cast_spans: std::collections::HashSet::new(),
        type_scopes: vec![HashMap::new()],
        non_negative_scopes: vec![HashMap::new()],
        deferred_scopes: vec![HashMap::new()],
        whole_assignments: HashSet::new(),
        has_allocator,
        shadowed_prims,
        allocators,
        ne_guards: Vec::new(),
        associated_types: HashMap::new(),
        names: fixed::Names::of(file),
        context: fixed::Context::default(),
    };
    finder.visit_file(file);
    finder.found.not_constant = finder.names.not_constant;
    finder.found
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StaticFloatKind {
    Other,
    Float,
    NonNegativeFloat,
}

struct Binding {
    bit_type: Option<LocalBitType>,
    // Pointer-sized integers have no fixed bit width across targets.
    is_usize: bool,
    slice_ref: bool,
}

struct Finder<'s> {
    error_values: &'s [&'s str],
    /// Names of the macros this file defines at its top level.
    local_macros: Vec<String>,
    source: &'s str,
    next_id: u32,
    found: Discovery,
    /// How many `const fn`, constants or other code the compiler runs (and so cannot ask at
    /// run time which mutant is on) the visitor is inside of. A closure, an `async` block or
    /// a function written inside such code runs when it is called, at run time: there it
    /// starts again from zero.
    const_depth: usize,
    /// How many `impl` blocks of a global allocator the visitor is inside of. Everything
    /// in one, closures and nested functions too, may run while the runtime allocates.
    allocator_depth: usize,
    /// Whether the visitor is directly inside a loop body (reset across functions/closures).
    in_loop: bool,
    /// Whether the innermost enclosing loop is a `for` or `while` (always unit-typed, so
    /// inserting a value-less `break;` for a `continue` mutation cannot conflict with a
    /// value-bearing `break expr;` or diverging `loop`).
    loop_allows_unit_break: bool,
    /// Where the ranges start that a `for` runs through directly.
    for_ranges: std::collections::HashSet<usize>,
    /// Where the ranges start that an enclosing indexing probe already claimed.
    indexed_ranges: std::collections::HashSet<usize>,
    /// Source byte spans `(start, end)` already wrapped with a runtime cast-type probe.
    probed_cast_spans: std::collections::HashSet<(usize, usize)>,
    /// Lexical stack of static primitive-type bindings for disjoint bitop analysis.
    /// `Some(ty)` records a known primitive/slice type; `None` records a shadowing
    /// binding whose type is unknown so outer bindings of the same name are hidden.
    type_scopes: Vec<HashMap<String, Binding>>,
    /// Lexical stack of static float / non-negative value bindings for rounding-gap hints
    /// and `likely_equivalent` annotations. `Other` explicitly shadows outer bindings.
    non_negative_scopes: Vec<HashMap<String, StaticFloatKind>>,
    /// Lexical stack of the local variables declared without a value (`let total;`): `true`
    /// while the variable may still be without one where the visitor is. Deleting the
    /// assignment that gives it its value would make a later use of it fail to compile.
    deferred_scopes: Vec<HashMap<String, bool>>,
    /// Where the compound assignments start that are a whole statement, a match arm or a
    /// closure body: there the temporaries of their value are dropped where the probe's
    /// own block ends.
    whole_assignments: HashSet<usize>,
    /// Whether this file implements a global allocator. Code that a `static` runs to get
    /// its value (`LazyLock::new(|| ..)`) holds the static's lock while it runs; a probe
    /// there may allocate, and an allocator that reads the static would wait for itself.
    has_allocator: bool,
    /// Primitive type names (integers, floats, `bool`, `char`) shadowed anywhere in this
    /// file by type aliases, structs, enums, unions, traits, explicit `use` imports, or
    /// type parameters.
    shadowed_prims: Vec<String>,
    /// What names the global allocator's trait and its type in this file.
    allocators: Allocators,
    /// Active `(lhs_tokens, rhs_tokens)` pairs guaranteed unequal by an enclosing pure
    /// `if lhs != rhs { return ...; }` guard.
    ne_guards: Vec<(String, String)>,
    /// The types that the innermost `impl` block gives names to (`type Target = str;`).
    associated_types: HashMap<String, syn::Type>,
    /// Which names of the file stand for something that never changes.
    names: fixed::Names,
    /// What `Self` and the types are where the visitor is.
    context: fixed::Context,
}

/// The associated types an `impl` block defines, by name. Not one that is defined twice
/// (each under a `cfg`: it depends on the build which holds), nor one with type
/// parameters. Lifetime parameters do not matter to the values of a type.
fn associated_types(items: &[syn::ImplItem]) -> HashMap<String, syn::Type> {
    let mut defined: HashMap<String, Option<syn::Type>> = HashMap::new();
    for item in items {
        let syn::ImplItem::Type(item) = item else {
            continue;
        };
        let only_lifetimes = (item.generics.params.iter())
            .all(|param| matches!(param, syn::GenericParam::Lifetime(_)));
        defined
            .entry(item.ident.to_string())
            .and_modify(|ty| *ty = None)
            .or_insert_with(|| only_lifetimes.then(|| item.ty.clone()));
    }
    (defined.into_iter())
        .filter_map(|(name, ty)| Some((name, ty?)))
        .collect()
}

/// The most associated types that are written out in one return type, and the most types it
/// may then be made of. Those of a tuple or a map multiply the values, and definitions that
/// name each other twice (`type B = (Self::A, Self::A);`) double them at every step.
const MOST_WRITTEN_OUT: usize = 6;

/// How many types without arguments of their own a type is made of: 3 for
/// `HashMap<String, (u8, u8)>`.
fn innermost_types(ty: &syn::Type) -> usize {
    struct Innermost(usize);
    impl<'ast> Visit<'ast> for Innermost {
        fn visit_type_path(&mut self, node: &'ast syn::TypePath) {
            let before = self.0;
            visit::visit_type_path(self, node);
            self.0 += usize::from(self.0 == before);
        }
    }
    let mut innermost = Innermost(0);
    innermost.visit_type(ty);
    innermost.0
}

/// What is being written out: the names whose types are being looked into, for a definition
/// that goes round in circles, and how many were written out so far.
#[derive(Default)]
struct WrittenOut {
    within: Vec<String>,
    count: usize,
}

/// Puts the types that `known` has for `Self::<Name>` in the place of those paths.
fn expand_associated(
    ty: &mut syn::Type,
    known: &HashMap<String, syn::Type>,
    written: &mut WrittenOut,
) {
    fn in_arguments(
        path: &mut syn::Path,
        known: &HashMap<String, syn::Type>,
        written: &mut WrittenOut,
    ) {
        for segment in &mut path.segments {
            let syn::PathArguments::AngleBracketed(list) = &mut segment.arguments else {
                continue;
            };
            for argument in &mut list.args {
                match argument {
                    syn::GenericArgument::Type(ty) => expand_associated(ty, known, written),
                    syn::GenericArgument::AssocType(item) => {
                        expand_associated(&mut item.ty, known, written);
                    }
                    _ => {}
                }
            }
        }
    }
    match ty {
        syn::Type::Paren(inner) => expand_associated(&mut inner.elem, known, written),
        syn::Type::Group(inner) => expand_associated(&mut inner.elem, known, written),
        syn::Type::Reference(inner) => expand_associated(&mut inner.elem, known, written),
        syn::Type::Slice(inner) => expand_associated(&mut inner.elem, known, written),
        syn::Type::Array(inner) => expand_associated(&mut inner.elem, known, written),
        syn::Type::Tuple(tuple) => {
            for elem in &mut tuple.elems {
                expand_associated(elem, known, written);
            }
        }
        syn::Type::ImplTrait(opaque) => {
            for bound in &mut opaque.bounds {
                if let syn::TypeParamBound::Trait(bound) = bound {
                    in_arguments(&mut bound.path, known, written);
                }
            }
        }
        syn::Type::Path(path) => {
            if let Some(name) = associated_name(path)
                && let Some(definition) = known.get(&name)
                && !written.within.contains(&name)
                && written.count <= MOST_WRITTEN_OUT
            {
                let mut definition = definition.clone();
                written.count += 1;
                written.within.push(name);
                expand_associated(&mut definition, known, written);
                written.within.pop();
                *ty = definition;
            } else {
                in_arguments(&mut path.path, known, written);
            }
        }
        _ => {}
    }
}

/// `Name` for the type `Self::Name`, also with lifetimes (`Self::Name<'a>`).
fn associated_name(ty: &syn::TypePath) -> Option<String> {
    let mut segments = ty.path.segments.iter();
    let (Some(of), Some(name), None) = (segments.next(), segments.next(), segments.next()) else {
        return None;
    };
    let plain = match &name.arguments {
        syn::PathArguments::None => true,
        syn::PathArguments::AngleBracketed(list) => {
            (list.args.iter()).all(|argument| matches!(argument, syn::GenericArgument::Lifetime(_)))
        }
        syn::PathArguments::Parenthesized(_) => false,
    };
    (ty.qself.is_none() && of.ident == "Self" && plain).then(|| name.ident.to_string())
}

impl Finder<'_> {
    /// The return type with the associated types of the `impl` block written out
    /// (`&Self::Target` as `&str`): the values to return in its place go by the type.
    /// As it was where that would be more than `MOST_WRITTEN_OUT`.
    fn resolved_output(&self, output: &syn::ReturnType) -> syn::ReturnType {
        let mut resolved = output.clone();
        let mut written = WrittenOut::default();
        if let syn::ReturnType::Type(_, ty) = &mut resolved {
            expand_associated(ty, &self.associated_types, &mut written);
            if written.count > 0
                && (written.count > MOST_WRITTEN_OUT || innermost_types(ty) > MOST_WRITTEN_OUT)
            {
                return output.clone();
            }
        }
        resolved
    }

    /// Registers the sites of a function as a whole: its result (for `bool` and
    /// `Option<T>`), and its body replaced by each value its return type suggests.
    fn function_sites(
        &mut self,
        attrs: &[syn::Attribute],
        sig: &syn::Signature,
        body: &syn::Block,
    ) {
        if body.stmts.is_empty() {
            return;
        }
        let braces = body.brace_token.span;
        let (Some((_, mut start)), Some((end, _)), Some((sig_start, sig_end))) = (
            self.range(braces.open()),
            self.range(braces.close()),
            self.range(sig.span()),
        ) else {
            return;
        };
        // Inner attributes (`#![allow(...)]`) must stay at the very start of the body block,
        // before any statement inserted by a Body or Return probe.
        for attr in attrs {
            if matches!(attr.style, syn::AttrStyle::Inner(_))
                && let Some((_, attr_end)) = self.range(attr.span())
            {
                start = start.max(attr_end);
            }
        }
        if !in_order(start, end) {
            return;
        }
        let at = sig.span().start();
        let text = self.source[sig_start..sig_end].to_string();
        let (sole_expr, sole_plain) = match &body.stmts[..] {
            [syn::Stmt::Expr(expr, None)] => {
                let range = self.range(expr.span());
                (range, range.filter(|_| does_nothing_else(expr)))
            }
            _ => (None, None),
        };
        let push = |finder: &mut Self, kind: SiteKind| {
            finder.add(Site {
                id: 0,
                kind,
                line: at.line,
                column: at.column + 1,
                start,
                end,
                text: text.clone(),
            });
        };
        let name = sig.ident.to_string();
        let written = sole_expr.map(|(from, to)| tokens_of(&self.source[from..to]));
        let is_constant_result = sig.inputs.is_empty()
            && written
                .as_deref()
                .is_some_and(|text| matches!(text, "true" | "false" | "None"));
        if let Some(option) = self.result_kind(&sig.output)
            && !may_bypass_result_probe(body)
            && !is_constant_result
        {
            let kind = SiteKind::Return {
                name: name.clone(),
                option,
                sole_expr,
            };
            push(self, kind);
        }
        // Deleting the only statement of a function that returns nothing is the same
        // mutant as an empty body.
        let one_deletable_statement = matches!(sig.output, syn::ReturnType::Default)
            && matches!(&body.stmts[..], [syn::Stmt::Expr(expr, Some(_))] if deletable(expr));
        if sig.unsafety.is_some() {
            return;
        }
        if one_deletable_statement {
            self.found.single_statement_bodies.push(name);
            return;
        }
        let output = self.resolved_output(&sig.output);
        // `fn new() -> Self { Self::default() }`: the same program as `Default::default()`.
        let is_default = matches!(&body.stmts[..], [syn::Stmt::Expr(expr, None)]
            if self.names.is_default_of(expr, &output, &self.context));
        let is_written = |value: &str| {
            is_default && value == "Default::default()"
                || written
                    .as_deref()
                    .is_some_and(|text| text == tokens_of(value))
        };
        let values = |extended| {
            let of = |names| body_values_with_errors(&output, self.error_values, extended, names);
            of(Names::Prelude)
                .into_iter()
                .zip(of(Names::Path))
                .map(|(value, code)| {
                    let code = (code != value).then_some(code);
                    (value, code)
                })
                .collect::<Vec<(String, Option<String>)>>()
        };
        let (probe_values, all_values) = (values(false), values(true));
        // tmt:ignore performance only: the set answers what `probe_values.contains` answers
        let probe_index = (probe_values.len() > 32).then(|| {
            probe_values
                .iter()
                .map(|(value, _)| value.as_str())
                .collect::<HashSet<_>>()
        });
        for (value, code) in &probe_values {
            if !is_written(value) {
                push(
                    self,
                    SiteKind::Body {
                        name: name.clone(),
                        value: value.clone(),
                        code: code.clone(),
                        sole_expr: sole_plain,
                    },
                );
            }
        }
        let mut probe_extended = None;
        for (value, code) in all_values {
            let is_probe = probe_index.as_ref().map_or_else(
                || probe_values.iter().any(|(probed, _)| *probed == value),
                |index| index.contains(value.as_str()),
            );
            if !is_probe && !is_written(&value) {
                let kind = SiteKind::Body {
                    name: name.clone(),
                    value,
                    code,
                    sole_expr: sole_plain,
                };
                if *probe_extended.get_or_insert_with(|| {
                    !body
                        .stmts
                        .iter()
                        .any(|stmt| matches!(stmt, syn::Stmt::Item(_)))
                        && can_probe_extended(&output)
                }) {
                    push(self, kind);
                } else {
                    self.add_rebuild(Site {
                        id: NO_ID,
                        kind,
                        line: at.line,
                        column: at.column + 1,
                        start,
                        end,
                        text: text.clone(),
                    });
                }
            }
        }
    }

    fn pure_ne_guard(
        &self,
        cond: &syn::Expr,
        then_branch: &syn::Block,
    ) -> Option<(String, String)> {
        let syn::Expr::Binary(bin) = strip_parens_ref(cond) else {
            return None;
        };
        if !matches!(bin.op, syn::BinOp::Ne(_)) {
            return None;
        }
        if !is_pure_guard_operand(&bin.left) || !is_pure_guard_operand(&bin.right) {
            return None;
        }
        // Only apply when the guarded block is a single pure expression or `return <expr>`,
        // so neither operand can be mutated before the inner comparison executes.
        let inner = match &then_branch.stmts[..] {
            [syn::Stmt::Expr(syn::Expr::Return(ret), _)] => ret.expr.as_deref()?,
            [syn::Stmt::Expr(expr, None)] => expr,
            _ => return None,
        };
        if !is_pure_guard_body(inner) {
            return None;
        }
        let (l_start, l_end) = self.range(bin.left.span())?;
        let (r_start, r_end) = self.range(bin.right.span())?;
        Some((
            tokens_of(&self.source[l_start..l_end]),
            tokens_of(&self.source[r_start..r_end]),
        ))
    }

    /// Whether the two operands of a comparison are known to be of a primitive type (a
    /// number, `bool`, `char`): at least one by the type it was declared with, the other
    /// one too or a literal. For those `a != b` rules out that the order calls them equal.
    /// A type that defines `PartialEq` and `PartialOrd` itself may have the two disagree,
    /// and what is read from a `!=` guard says nothing about its order.
    fn compares_primitives(&self, left: &syn::Expr, right: &syn::Expr) -> bool {
        matches!(
            (self.primitive_operand(left), self.primitive_operand(right)),
            (Some(true), Some(_)) | (Some(_), Some(true))
        )
    }

    /// `Some(true)` for a name bound with a primitive type, `Some(false)` for a literal
    /// (it takes the type of what it is compared with), `None` for anything else.
    fn primitive_operand(&self, expr: &syn::Expr) -> Option<bool> {
        match strip_parens_ref(expr) {
            syn::Expr::Lit(syn::ExprLit { lit, .. }) => matches!(
                lit,
                syn::Lit::Int(_)
                    | syn::Lit::Float(_)
                    | syn::Lit::Bool(_)
                    | syn::Lit::Char(_)
                    | syn::Lit::Byte(_)
            )
            .then_some(false),
            syn::Expr::Path(path) if path.qself.is_none() => {
                let name = path.path.get_ident()?.to_string();
                let primitive = matches!(self.lookup_type(&name), Some(LocalBitType::Value(_)))
                    || matches!(
                        self.lookup_float_kind(&name),
                        StaticFloatKind::Float | StaticFloatKind::NonNegativeFloat
                    );
                primitive.then_some(true)
            }
            syn::Expr::Reference(reference) if reference.mutability.is_none() => {
                self.primitive_operand(&reference.expr)
            }
            syn::Expr::Unary(syn::ExprUnary {
                op: syn::UnOp::Neg(_),
                expr,
                ..
            }) => self.primitive_operand(expr),
            _ => None,
        }
    }

    fn is_guarded_ne(&self, lhs: &str, rhs: &str) -> bool {
        let lt = tokens_of(lhs);
        let rt = tokens_of(rhs);
        self.ne_guards
            .iter()
            .any(|(gl, gr)| (*gl == lt && *gr == rt) || (*gl == rt && *gr == lt))
    }

    /// `Some(None)` for a function that returns `bool`, `Some(Some(type))` for one that
    /// returns `Option<T>` written in a way a `let` can repeat.
    fn result_kind(&self, output: &syn::ReturnType) -> Option<Option<String>> {
        let syn::ReturnType::Type(_, ty) = output else {
            return None;
        };
        match &**ty {
            // `<T>::bool` and `<T as Tr>::bool` are not a single identifier either.
            syn::Type::Path(p) if p.path.is_ident("bool") => Some(None),
            syn::Type::Path(p)
                if p.qself.is_none()
                    && p.path.segments.last().is_some_and(|s| {
                        s.ident == "Option"
                            && matches!(s.arguments, syn::PathArguments::AngleBracketed(_))
                    }) =>
            {
                match self
                    .range(ty.span())
                    .map(|(from, to)| &self.source[from..to])
                {
                    // `impl Trait` cannot be written in a `let`.
                    Some(written) if !written.contains("impl ") => {
                        // Do not duplicate line breaks in the inserted type. A literal
                        // may still contain a newline after tokenization.
                        let ty = if written.contains('\n') {
                            tokens_of(written)
                        } else {
                            written.to_owned()
                        };
                        (!ty.contains('\n')).then_some(Some(ty))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }
    fn range(&self, span: Span) -> Option<(usize, usize)> {
        let range = span.byte_range();
        // Spans produced by macro hygiene tricks or empty token streams carry no location.
        // tmt:ignore defensive: every span of a file parsed from `source` lies inside it
        let located = !range.is_empty() && self.source.get(range.clone()).is_some();
        located.then_some((range.start, range.end))
    }

    fn push(&mut self, kind: SiteKind, start: usize, end: usize, span: Span) {
        let at = span.start();
        self.add(Site {
            id: 0,
            kind,
            line: at.line,
            column: at.column + 1,
            start,
            end,
            text: self.source[start..end].to_string(),
        });
    }

    /// The value of a `const` or `static`. The compiler computes it: like the code of a
    /// `const fn`, it is mutated by building.
    fn constant(&mut self, attrs: &[syn::Attribute], value: &syn::Expr) {
        if !is_test_only(attrs) && !is_skipped(attrs) {
            self.const_depth += 1;
            self.visit_expr(value);
            self.const_depth -= 1;
        }
    }

    fn typed_constant(
        &mut self,
        attrs: &[syn::Attribute],
        ty: &syn::Type,
        value: Option<&syn::Expr>,
    ) {
        if !is_test_only(attrs) && !is_skipped(attrs) {
            self.visit_type(ty);
            if let Some(value) = value {
                self.constant(&[], value);
            }
        }
    }

    /// Registers a site: numbered, or among those that need a build of their own.
    fn add_rebuild(&mut self, mut site: Site) {
        site.id = NO_ID;
        self.found.rebuild_sites.push(site);
    }

    /// Whether a site here can only be mutated by building it: the code cannot ask at run
    /// time which mutant is on, or must not.
    fn builds_only(&self) -> bool {
        self.const_depth > 0 || self.allocator_depth > 0
    }

    fn add(&mut self, mut site: Site) {
        if self.builds_only() {
            self.add_rebuild(site);
        } else {
            site.id = self.next_id;
            self.found.sites.push(site);
            self.next_id += 1;
        }
    }

    fn push_type_scope(&mut self) {
        self.type_scopes.push(HashMap::new());
        self.non_negative_scopes.push(HashMap::new());
        self.deferred_scopes.push(HashMap::new());
    }

    fn pop_type_scope(&mut self) {
        if self.type_scopes.len() > 1 {
            self.type_scopes.pop();
        }
        if self.non_negative_scopes.len() > 1 {
            self.non_negative_scopes.pop();
        }
        if self.deferred_scopes.len() > 1 {
            self.deferred_scopes.pop();
        }
    }

    /// Notes a compound assignment that is a whole statement, arm or closure body.
    fn note_whole_assignment(&mut self, expr: &syn::Expr) {
        if let syn::Expr::Binary(binary) = expr
            && is_assign_op(&binary.op)
            && let Some((start, _)) = self.range(binary.span())
        {
            self.whole_assignments.insert(start);
        }
    }

    /// Whether the variable of this name may still be without a value here.
    fn may_be_uninitialized(&self, name: &str) -> bool {
        self.deferred_scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).copied())
            .unwrap_or(false)
    }

    fn set_initialized(&mut self, name: String, uninitialized: bool) {
        if let Some(scope) = self.deferred_scopes.last_mut() {
            scope.insert(name, uninitialized);
        }
    }

    fn bind_type(&mut self, name: String, ty: Option<LocalBitType>) {
        self.set_initialized(name.clone(), false);
        if let Some(scope) = self.non_negative_scopes.last_mut() {
            scope.insert(name.clone(), StaticFloatKind::Other);
        }
        if let Some(scope) = self.type_scopes.last_mut() {
            scope.insert(
                name,
                Binding {
                    bit_type: ty,
                    is_usize: false,
                    slice_ref: false,
                },
            );
        }
    }

    fn bind_float_kind(&mut self, name: String, kind: StaticFloatKind) {
        if let Some(scope) = self.non_negative_scopes.last_mut() {
            scope.insert(name, kind);
        }
    }

    fn lookup_float_kind(&self, name: &str) -> StaticFloatKind {
        for scope in self.non_negative_scopes.iter().rev() {
            if let Some(&entry) = scope.get(name) {
                return entry;
            }
        }
        StaticFloatKind::Other
    }

    fn is_primitive_float_type(&self, ty: &syn::Type) -> bool {
        let syn::Type::Path(tp) = strip_type_wrappers(ty) else {
            return false;
        };
        if tp.qself.is_some() {
            return false;
        }
        let Some(ident) = tp.path.get_ident() else {
            return false;
        };
        let name = ident.to_string();
        !self.shadowed_prims.contains(&name) && matches!(name.as_str(), "f32" | "f64")
    }

    fn is_known_primitive_float(&self, expr: &syn::Expr) -> bool {
        match expr {
            syn::Expr::Paren(p) => self.is_known_primitive_float(&p.expr),
            syn::Expr::Group(g) => self.is_known_primitive_float(&g.expr),
            syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Float(_),
                ..
            }) => true,
            syn::Expr::Path(path) if path.qself.is_none() => {
                path.path.get_ident().is_some_and(|ident| {
                    matches!(
                        self.lookup_float_kind(&ident.to_string()),
                        StaticFloatKind::Float | StaticFloatKind::NonNegativeFloat
                    )
                })
            }
            syn::Expr::Cast(cast) => self.is_primitive_float_type(&cast.ty),
            syn::Expr::Unary(syn::ExprUnary {
                op: syn::UnOp::Neg(_),
                expr,
                ..
            }) => self.is_known_primitive_float(expr),
            syn::Expr::Binary(bin) => {
                matches!(
                    bin.op,
                    syn::BinOp::Add(_)
                        | syn::BinOp::Sub(_)
                        | syn::BinOp::Mul(_)
                        | syn::BinOp::Div(_)
                        | syn::BinOp::Rem(_)
                ) && self.is_known_primitive_float(&bin.left)
                    && self.is_known_primitive_float(&bin.right)
            }
            syn::Expr::MethodCall(call) => {
                let name = call.method.to_string();
                ((matches!(
                    name.as_str(),
                    "abs" | "sqrt" | "floor" | "ceil" | "round" | "trunc"
                ) && call.args.is_empty())
                    || (name == "hypot" && call.args.len() == 1))
                    && self.is_known_primitive_float(&call.receiver)
            }
            _ => false,
        }
    }

    fn is_statically_non_negative(&self, expr: &syn::Expr) -> bool {
        match expr {
            syn::Expr::Paren(p) => self.is_statically_non_negative(&p.expr),
            syn::Expr::Group(g) => self.is_statically_non_negative(&g.expr),
            syn::Expr::Lit(syn::ExprLit { lit, .. }) => {
                matches!(lit, syn::Lit::Float(_) | syn::Lit::Int(_))
            }
            syn::Expr::Path(path) if path.qself.is_none() => {
                path.path.get_ident().is_some_and(|ident| {
                    self.lookup_float_kind(&ident.to_string()) == StaticFloatKind::NonNegativeFloat
                })
            }
            syn::Expr::MethodCall(call) => {
                let name = call.method.to_string();
                if ((matches!(name.as_str(), "abs" | "sqrt") && call.args.is_empty())
                    || (name == "hypot" && call.args.len() == 1))
                    && self.is_known_primitive_float(&call.receiver)
                {
                    true
                } else if matches!(name.as_str(), "floor" | "ceil" | "round" | "trunc")
                    && call.args.is_empty()
                {
                    self.is_statically_non_negative(&call.receiver)
                } else {
                    false
                }
            }
            syn::Expr::Binary(bin) => {
                matches!(
                    bin.op,
                    syn::BinOp::Add(_) | syn::BinOp::Mul(_) | syn::BinOp::Div(_)
                ) && self.is_statically_non_negative(&bin.left)
                    && self.is_statically_non_negative(&bin.right)
            }
            syn::Expr::Cast(cast) => {
                self.is_non_negative_preserving_cast_type(&cast.ty)
                    && self.is_statically_non_negative(&cast.expr)
            }
            _ => false,
        }
    }

    fn is_non_negative_preserving_cast_type(&self, ty: &syn::Type) -> bool {
        let syn::Type::Path(tp) = strip_type_wrappers(ty) else {
            return false;
        };
        if tp.qself.is_some() {
            return false;
        }
        let Some(ident) = tp.path.get_ident() else {
            return false;
        };
        let name = ident.to_string();
        if self.shadowed_prims.contains(&name) {
            return false;
        }
        matches!(
            name.as_str(),
            "f32" | "f64" | "u8" | "u16" | "u32" | "u64" | "u128" | "usize"
        )
    }

    fn lookup_type(&self, name: &str) -> Option<LocalBitType> {
        self.lookup_binding(name)?.bit_type
    }

    fn lookup_binding(&self, name: &str) -> Option<&Binding> {
        self.type_scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name))
    }

    fn seed_item_constants(&mut self, items: &[syn::Item]) {
        for item in items {
            match item {
                syn::Item::Const(c) if !is_test_only(&c.attrs) => {
                    let ty = (!has_cfg_attr(&c.attrs))
                        .then(|| parse_local_bit_type(&c.ty, &self.shadowed_prims))
                        .flatten();
                    self.bind_type(c.ident.to_string(), ty);
                }
                syn::Item::Static(s) if !is_test_only(&s.attrs) => {
                    let ty = (!has_cfg_attr(&s.attrs))
                        .then(|| parse_local_bit_type(&s.ty, &self.shadowed_prims))
                        .flatten();
                    self.bind_type(s.ident.to_string(), ty);
                }
                _ => {}
            }
        }
    }

    fn bind_pat_unknown(&mut self, pat: &syn::Pat) {
        let mut names = Vec::new();
        collect_pat_idents(pat, &mut names);
        for name in names {
            self.bind_type(name, None);
        }
    }

    fn bind_pat_with_type(&mut self, pat: &syn::Pat, ty: &syn::Type) {
        match pat {
            syn::Pat::Ident(ident) => {
                let parsed = parse_local_bit_type(ty, &self.shadowed_prims);
                let name = ident.ident.to_string();
                self.bind_type(name.clone(), parsed);
                if let Some(binding) = self
                    .type_scopes
                    .last_mut()
                    .and_then(|scope| scope.get_mut(&name))
                {
                    binding.is_usize = matches!(ty, syn::Type::Path(p) if p.qself.is_none() && p.path.is_ident("usize"))
                        && !self.shadowed_prims.iter().any(|s| s == "usize");
                    if let syn::Type::Reference(reference) = ty {
                        binding.slice_ref = matches!(&*reference.elem, syn::Type::Slice(_))
                            || matches!(&*reference.elem, syn::Type::Path(p) if p.qself.is_none() && p.path.is_ident("str") && !self.shadowed_prims.iter().any(|s| s == "str"));
                    }
                }
                if self.is_primitive_float_type(ty) {
                    self.bind_float_kind(name, StaticFloatKind::Float);
                }
                if let Some((_, subpat)) = &ident.subpat {
                    self.bind_pat_with_type(subpat, ty);
                }
            }
            syn::Pat::Reference(reference) => {
                if let syn::Type::Reference(ty_ref) = strip_type_wrappers(ty) {
                    self.bind_pat_with_type(&reference.pat, &ty_ref.elem);
                } else {
                    self.bind_pat_with_type(&reference.pat, ty);
                }
            }
            syn::Pat::Type(typed) => self.bind_pat_with_type(&typed.pat, &typed.ty),
            syn::Pat::Paren(inner) => self.bind_pat_with_type(&inner.pat, ty),
            syn::Pat::Tuple(tuple) => {
                if let syn::Type::Tuple(ty_tuple) = strip_type_wrappers(ty)
                    && tuple.elems.len() == ty_tuple.elems.len()
                {
                    for (sub_pat, sub_ty) in tuple.elems.iter().zip(ty_tuple.elems.iter()) {
                        self.bind_pat_with_type(sub_pat, sub_ty);
                    }
                } else {
                    self.bind_pat_unknown(pat);
                }
            }
            syn::Pat::Slice(slice) => {
                let elem_ty = match strip_type_wrappers(ty) {
                    syn::Type::Array(arr) => Some(&*arr.elem),
                    syn::Type::Slice(sl) => Some(&*sl.elem),
                    syn::Type::Reference(r) => match strip_type_wrappers(&r.elem) {
                        syn::Type::Array(arr) => Some(&*arr.elem),
                        syn::Type::Slice(sl) => Some(&*sl.elem),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(elem_ty) = elem_ty {
                    for elem in &slice.elems {
                        self.bind_pat_with_type(elem, elem_ty);
                    }
                } else {
                    self.bind_pat_unknown(pat);
                }
            }
            _ => self.bind_pat_unknown(pat),
        }
    }

    fn bind_sig_inputs(&mut self, sig: &syn::Signature) {
        for arg in &sig.inputs {
            if let syn::FnArg::Typed(typed) = arg {
                self.bind_pat_with_type(&typed.pat, &typed.ty);
            }
        }
    }

    fn referenced_local_types(
        &self,
        lhs: &syn::Expr,
        rhs: &syn::Expr,
    ) -> Vec<(String, LocalBitType)> {
        let mut names = BTreeSet::new();
        collect_expr_idents(lhs, &mut names);
        collect_expr_idents(rhs, &mut names);
        names
            .into_iter()
            .filter_map(|name| self.lookup_type(&name).map(|ty| (name, ty)))
            .collect()
    }

    fn infer_init_local_type(&self, expr: &syn::Expr) -> Option<LocalBitType> {
        let mut names = BTreeSet::new();
        collect_expr_idents(expr, &mut names);
        let snapshot: Vec<(String, LocalBitType)> = names
            .into_iter()
            .filter_map(|name| self.lookup_type(&name).map(|ty| (name, ty)))
            .collect();
        if let Some(ty) = infer_bit_value_type(expr, &snapshot, &self.shadowed_prims) {
            return Some(LocalBitType::Value(ty));
        }
        // Propagate slice/array bindings (`let bytes = buf;` or `let bytes = &buf;`).
        let mut inner = expr;
        loop {
            match inner {
                syn::Expr::Paren(e) => inner = &e.expr,
                syn::Expr::Group(e) => inner = &e.expr,
                syn::Expr::Reference(e) => inner = &e.expr,
                _ => break,
            }
        }
        if let syn::Expr::Path(path) = inner
            && path.qself.is_none()
            && let Some(ident) = path.path.get_ident()
        {
            return self.lookup_type(&ident.to_string());
        }
        None
    }
    fn collect_cast_probes(
        &mut self,
        lhs: &syn::Expr,
        rhs: &syn::Expr,
    ) -> Vec<(u32, usize, usize)> {
        let mut raw = Vec::new();
        collect_cast_expr_spans(lhs, &self.shadowed_prims, &mut raw);
        collect_cast_expr_spans(rhs, &self.shadowed_prims, &mut raw);
        let mut out = Vec::new();
        for span in raw {
            let Some((start, end)) = self.range(span) else {
                continue;
            };
            if self.probed_cast_spans.insert((start, end)) {
                let slot = out.len() as u32;
                out.push((slot, start, end));
            }
        }
        out
    }
}

fn strip_expr_parens(mut expr: &syn::Expr) -> &syn::Expr {
    loop {
        match expr {
            syn::Expr::Paren(inner) => expr = &inner.expr,
            syn::Expr::Group(inner) => expr = &inner.expr,
            _ => return expr,
        }
    }
}

fn is_prim_from_call(call: &syn::ExprCall, shadowed_prims: &[String]) -> bool {
    if call.args.len() != 1 {
        return false;
    }
    let syn::Expr::Path(path) = &*call.func else {
        return false;
    };
    if path.qself.is_some() {
        return false;
    }
    let segs: Vec<&syn::PathSegment> = path.path.segments.iter().collect();
    if !segs.iter().all(|s| s.arguments.is_none()) {
        return false;
    }
    match segs.as_slice() {
        [ty, method] if method.ident == "from" => {
            let name = ty.ident.to_string();
            is_prim_type_name(&name) && !shadowed_prims.contains(&name)
        }
        [root, prim, ty, method]
            if (root.ident == "core" || root.ident == "std")
                && prim.ident == "primitive"
                && method.ident == "from"
                && (path.path.leading_colon.is_some()
                    || !shadowed_prims.contains(&root.ident.to_string())) =>
        {
            is_prim_type_name(&ty.ident.to_string())
        }
        _ => false,
    }
}

fn is_prim_cast_target(ty: &syn::Type, shadowed_prims: &[String]) -> bool {
    let syn::Type::Path(path) = strip_type_wrappers(ty) else {
        return false;
    };
    if path.qself.is_some() {
        return false;
    }
    let segs: Vec<&syn::PathSegment> = path.path.segments.iter().collect();
    if !segs.iter().all(|s| s.arguments.is_none()) {
        return false;
    }
    match segs.as_slice() {
        [only] => {
            let name = only.ident.to_string();
            is_prim_type_name(&name) && !shadowed_prims.contains(&name)
        }
        [root, prim, name]
            if (root.ident == "core" || root.ident == "std")
                && prim.ident == "primitive"
                && (path.path.leading_colon.is_some()
                    || !shadowed_prims.contains(&root.ident.to_string())) =>
        {
            is_prim_type_name(&name.ident.to_string())
        }
        _ => false,
    }
}

fn collect_cast_expr_spans(expr: &syn::Expr, shadowed_prims: &[String], out: &mut Vec<Span>) {
    struct CastSpans<'a>(&'a mut Vec<Span>, &'a [String]);
    impl<'ast> Visit<'ast> for CastSpans<'_> {
        fn visit_expr_cast(&mut self, node: &'ast syn::ExprCast) {
            // Only observe casts to primitive type names (`as u32`, `as usize`, etc.),
            // never pointer casts (`as *mut u8` or `type Ptr = *mut u8; p as Ptr`) where
            // wrapping `p: &mut T` in a value binding would turn a reborrow into a move.
            if is_prim_cast_target(&node.ty, self.1) {
                let inner = strip_expr_parens(&node.expr);
                if !matches!(inner, syn::Expr::Lit(_)) {
                    self.0.push(inner.span());
                }
                self.visit_expr(inner);
            }
        }
        fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
            if is_prim_from_call(node, self.1)
                && let Some(arg) = node.args.first()
            {
                let inner = strip_expr_parens(arg);
                if !matches!(inner, syn::Expr::Lit(_)) {
                    self.0.push(inner.span());
                }
                self.visit_expr(inner);
                return;
            }
            visit::visit_expr_call(self, node);
        }
        fn visit_block(&mut self, _: &'ast syn::Block) {}
        fn visit_expr_closure(&mut self, _: &'ast syn::ExprClosure) {}
        fn visit_expr_async(&mut self, _: &'ast syn::ExprAsync) {}
        fn visit_expr_const(&mut self, _: &'ast syn::ExprConst) {}
        fn visit_type(&mut self, _: &'ast syn::Type) {}
    }
    CastSpans(out, shadowed_prims).visit_expr(expr);
}

fn strip_type_wrappers(mut ty: &syn::Type) -> &syn::Type {
    loop {
        match ty {
            syn::Type::Paren(inner) => ty = &inner.elem,
            syn::Type::Group(inner) => ty = &inner.elem,
            _ => return ty,
        }
    }
}

fn collect_pat_idents(pat: &syn::Pat, out: &mut Vec<String>) {
    struct PatIdents<'a>(&'a mut Vec<String>);
    impl<'ast> Visit<'ast> for PatIdents<'_> {
        fn visit_pat_ident(&mut self, node: &'ast syn::PatIdent) {
            self.0.push(node.ident.to_string());
            visit::visit_pat_ident(self, node);
        }
        fn visit_expr(&mut self, _: &'ast syn::Expr) {}
        fn visit_type(&mut self, _: &'ast syn::Type) {}
    }
    PatIdents(out).visit_pat(pat);
}

/// Whether an assignment carries an attribute that may leave it out of the build.
fn is_conditional_assignment(assign: &syn::ExprAssign) -> bool {
    !assign.attrs.is_empty() || has_conditional_or_skip_attr(&assign.left)
}

/// The local variables an assignment writes: `x = ..`, `(a, b) = ..`, `[a, b] = ..`,
/// `S { a, b } = ..`.
fn assigned_names(left: &syn::Expr) -> Vec<String> {
    fn collect(expr: &syn::Expr, out: &mut Vec<String>) {
        match expr {
            syn::Expr::Path(e) if e.qself.is_none() => {
                if let Some(ident) = e.path.get_ident() {
                    out.push(ident.to_string());
                }
            }
            syn::Expr::Paren(e) => collect(&e.expr, out),
            syn::Expr::Group(e) => collect(&e.expr, out),
            syn::Expr::Tuple(e) => e.elems.iter().for_each(|elem| collect(elem, out)),
            syn::Expr::Array(e) => e.elems.iter().for_each(|elem| collect(elem, out)),
            syn::Expr::Call(e) => e.args.iter().for_each(|arg| collect(arg, out)),
            syn::Expr::Struct(e) => e.fields.iter().for_each(|field| collect(&field.expr, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    collect(left, &mut out);
    out
}

/// Whether the local variable `name` was given a value before `stmt` ends, even if
/// nothing seen so far gave it one: the statement reads it where it always runs, and the
/// compiler only accepts a read of a variable that has its value on every path. (The
/// read may move the value out, as with any variable; an assignment after that is
/// offered like any other.)
///
/// Only what the statement always evaluates counts: not a branch of an `if` or `match`,
/// the body of a loop, a labeled block, a closure or an `async` block, or the right of
/// `&&`/`||`. Macros are not looked into (one may write the variable), nor are nested
/// items or a block that declares the name again. Assignments in every branch are not
/// counted: a missed mutant, not a wrong one.
fn stmt_settles(stmt: &syn::Stmt, name: &str) -> bool {
    struct Reads<'n> {
        name: &'n str,
        found: bool,
    }
    impl<'ast> Visit<'ast> for Reads<'_> {
        fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
            if node.qself.is_none() && node.path.is_ident(self.name) {
                self.found = true;
            }
        }
        fn visit_expr_assign(&mut self, node: &'ast syn::ExprAssign) {
            if !assigned_names(&node.left).iter().any(|n| n == self.name) {
                self.visit_expr(&node.left);
            }
            self.visit_expr(&node.right);
        }
        fn visit_expr(&mut self, node: &'ast syn::Expr) {
            // Under `cfg`, the expression may not be built.
            if expr_attrs(node).is_empty() {
                visit::visit_expr(self, node);
            }
        }
        fn visit_block(&mut self, node: &'ast syn::Block) {
            let declares = node.stmts.iter().any(|stmt| {
                let syn::Stmt::Local(local) = stmt else {
                    return false;
                };
                let mut names = Vec::new();
                collect_pat_idents(&local.pat, &mut names);
                names.iter().any(|n| n == self.name)
            });
            if !declares {
                visit::visit_block(self, node);
            }
        }
        fn visit_local(&mut self, node: &'ast syn::Local) {
            // The `else` of a `let .. else` runs only when the pattern does not match.
            if node.attrs.is_empty()
                && let Some(init) = &node.init
            {
                self.visit_expr(&init.expr);
            }
        }
        fn visit_expr_if(&mut self, node: &'ast syn::ExprIf) {
            self.visit_expr(&node.cond);
        }
        fn visit_expr_match(&mut self, node: &'ast syn::ExprMatch) {
            self.visit_expr(&node.expr);
        }
        fn visit_expr_for_loop(&mut self, node: &'ast syn::ExprForLoop) {
            self.visit_expr(&node.expr);
        }
        fn visit_expr_binary(&mut self, node: &'ast syn::ExprBinary) {
            self.visit_expr(&node.left);
            if !matches!(node.op, syn::BinOp::And(_) | syn::BinOp::Or(_)) {
                self.visit_expr(&node.right);
            }
        }
        fn visit_expr_block(&mut self, node: &'ast syn::ExprBlock) {
            // A `break` out of a labeled block leaves before what follows in it.
            if node.label.is_none() {
                visit::visit_expr_block(self, node);
            }
        }
        fn visit_expr_while(&mut self, _: &'ast syn::ExprWhile) {}
        fn visit_expr_loop(&mut self, _: &'ast syn::ExprLoop) {}
        fn visit_expr_closure(&mut self, _: &'ast syn::ExprClosure) {}
        fn visit_expr_async(&mut self, _: &'ast syn::ExprAsync) {}
        fn visit_expr_try_block(&mut self, _: &'ast syn::ExprTryBlock) {}
        fn visit_macro(&mut self, _: &'ast syn::Macro) {}
        fn visit_item(&mut self, _: &'ast syn::Item) {}
    }
    let mut reads = Reads { name, found: false };
    match stmt {
        syn::Stmt::Local(local) => reads.visit_local(local),
        syn::Stmt::Expr(expr, _) => reads.visit_expr(expr),
        syn::Stmt::Macro(_) | syn::Stmt::Item(_) => {}
    }
    reads.found
}

fn collect_expr_idents(expr: &syn::Expr, out: &mut BTreeSet<String>) {
    struct ExprIdents<'a>(&'a mut BTreeSet<String>);
    impl<'ast> Visit<'ast> for ExprIdents<'_> {
        fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
            if node.qself.is_none()
                && let Some(ident) = node.path.get_ident()
            {
                self.0.insert(ident.to_string());
            }
        }
        fn visit_type(&mut self, _: &'ast syn::Type) {}
    }
    ExprIdents(out).visit_expr(expr);
}

fn has_cfg_attr(attrs: &[syn::Attribute]) -> bool {
    attrs
        .iter()
        .any(|a| a.path().is_ident("cfg") || a.path().is_ident("cfg_attr"))
}

fn collect_shadowed_prim_types(file: &syn::File) -> Vec<String> {
    struct Shadowed(BTreeSet<String>);
    impl Shadowed {
        fn record(&mut self, ident: &syn::Ident) {
            // `r#f64` names `f64`.
            let name = ident.unraw().to_string();
            if is_prim_type_name(&name)
                || matches!(
                    name.as_str(),
                    "f32" | "f64" | "str" | "core" | "std" | "From"
                )
            {
                self.0.insert(name);
            }
        }
        fn record_use_tree(&mut self, tree: &syn::UseTree) {
            match tree {
                syn::UseTree::Path(p) => self.record_use_tree(&p.tree),
                syn::UseTree::Name(n) => self.record(&n.ident),
                syn::UseTree::Rename(r) => self.record(&r.rename),
                syn::UseTree::Group(g) => {
                    for item in &g.items {
                        self.record_use_tree(item);
                    }
                }
                syn::UseTree::Glob(_) => {}
            }
        }
    }
    impl<'ast> Visit<'ast> for Shadowed {
        fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
            self.record(&node.ident);
            visit::visit_item_mod(self, node);
        }
        fn visit_item_type(&mut self, node: &'ast syn::ItemType) {
            self.record(&node.ident);
            visit::visit_item_type(self, node);
        }
        fn visit_item_struct(&mut self, node: &'ast syn::ItemStruct) {
            self.record(&node.ident);
            visit::visit_item_struct(self, node);
        }
        fn visit_item_enum(&mut self, node: &'ast syn::ItemEnum) {
            self.record(&node.ident);
            visit::visit_item_enum(self, node);
        }
        fn visit_item_union(&mut self, node: &'ast syn::ItemUnion) {
            self.record(&node.ident);
            visit::visit_item_union(self, node);
        }
        fn visit_item_trait(&mut self, node: &'ast syn::ItemTrait) {
            self.record(&node.ident);
            visit::visit_item_trait(self, node);
        }
        fn visit_item_trait_alias(&mut self, node: &'ast syn::ItemTraitAlias) {
            self.record(&node.ident);
            visit::visit_item_trait_alias(self, node);
        }
        fn visit_item_use(&mut self, node: &'ast syn::ItemUse) {
            self.record_use_tree(&node.tree);
            visit::visit_item_use(self, node);
        }
        // `fn f<u32: Ord>(a: u32)`: the parameter is the type of `a`.
        fn visit_type_param(&mut self, node: &'ast syn::TypeParam) {
            self.record(&node.ident);
            visit::visit_type_param(self, node);
        }
    }
    let mut found = Shadowed(BTreeSet::new());
    if file
        .attrs
        .iter()
        .any(|a| a.path().is_ident("no_implicit_prelude"))
    {
        found.0.insert("From".to_string());
    }
    found.visit_file(file);
    found.0.into_iter().collect()
}

fn cmp_op(op: &syn::BinOp) -> Option<CmpOp> {
    Some(match op {
        syn::BinOp::Lt(_) => CmpOp::Lt,
        syn::BinOp::Le(_) => CmpOp::Le,
        syn::BinOp::Gt(_) => CmpOp::Gt,
        syn::BinOp::Ge(_) => CmpOp::Ge,
        syn::BinOp::Eq(_) => CmpOp::Eq,
        syn::BinOp::Ne(_) => CmpOp::Ne,
        _ => return None,
    })
}

/// The arithmetic or bit operator, and whether it is the compound assignment form.
fn arith_op(op: &syn::BinOp) -> Option<(ArithOp, bool)> {
    use syn::BinOp as B;
    Some(match op {
        B::Add(_) => (ArithOp::Add, false),
        B::Sub(_) => (ArithOp::Sub, false),
        B::Mul(_) => (ArithOp::Mul, false),
        B::Div(_) => (ArithOp::Div, false),
        B::Rem(_) => (ArithOp::Rem, false),
        B::BitAnd(_) => (ArithOp::BitAnd, false),
        B::BitOr(_) => (ArithOp::BitOr, false),
        B::BitXor(_) => (ArithOp::BitXor, false),
        B::Shl(_) => (ArithOp::Shl, false),
        B::Shr(_) => (ArithOp::Shr, false),
        B::AddAssign(_) => (ArithOp::Add, true),
        B::SubAssign(_) => (ArithOp::Sub, true),
        B::MulAssign(_) => (ArithOp::Mul, true),
        B::DivAssign(_) => (ArithOp::Div, true),
        B::RemAssign(_) => (ArithOp::Rem, true),
        B::BitAndAssign(_) => (ArithOp::BitAnd, true),
        B::BitOrAssign(_) => (ArithOp::BitOr, true),
        B::BitXorAssign(_) => (ArithOp::BitXor, true),
        B::ShlAssign(_) => (ArithOp::Shl, true),
        B::ShrAssign(_) => (ArithOp::Shr, true),
        _ => return None,
    })
}

/// A place whose evaluation has no effect and cannot fail: a variable, a field of one, or
/// a dereference of one.
///
/// For numbers `place op= value` evaluates `value` first, for other types `place` first.
/// The probe evaluates the value first (see `render`), which is the same thing for other
/// types only when evaluating the place cannot be observed. Indexing can panic and calls
/// can do anything, so `v[i] += 1` and `f().x += 1` are not instrumented as operators
/// (they can still be deleted as statements). A dereference is taken to be plain: a
/// `DerefMut` with an effect is not assumed.
///
/// Soundness: this is what makes the compound-assignment probe evaluate what the
/// original evaluates, in an order no test can tell apart.
fn is_plain_place(expr: &syn::Expr) -> bool {
    if has_conditional_or_skip_attr(expr) {
        return false;
    }
    match expr {
        syn::Expr::Path(e) => e.attrs.is_empty(),
        syn::Expr::Field(e) => is_plain_place(&e.base),
        syn::Expr::Unary(syn::ExprUnary {
            op: syn::UnOp::Deref(_),
            expr,
            ..
        }) => is_plain_place(expr),
        syn::Expr::Paren(e) => is_plain_place(&e.expr),
        syn::Expr::Group(e) => is_plain_place(&e.expr),
        _ => false,
    }
}

/// The variable a place starts from: `x` of `x.a.b`, `*x` and `(*x).a`.
fn place_root(expr: &syn::Expr) -> Option<String> {
    match expr {
        syn::Expr::Path(e) => e.path.get_ident().map(|ident| ident.to_string()),
        syn::Expr::Field(e) => place_root(&e.base),
        syn::Expr::Unary(e) => place_root(&e.expr),
        syn::Expr::Paren(e) => place_root(&e.expr),
        syn::Expr::Group(e) => place_root(&e.expr),
        _ => None,
    }
}

/// Whether evaluating `value` may change where `place` is: it assigns to the variable
/// the place starts from or borrows that variable itself mutably (`p = &mut b`,
/// `swap(&mut p, ..)`), or hands its name to a macro. In `*p += { p = &mut b; 1 }` a
/// number is added to `b` and another type to what `p` pointed to before, so a probe,
/// which evaluates the value first, would be right for one and wrong for the other.
/// Calls of methods on the variable are not looked into: a method that changes where a
/// reference points needs `&mut &mut T`, which is not assumed.
fn writes_root(value: &syn::Expr, place: &syn::Expr) -> bool {
    struct Writes<'a> {
        root: &'a str,
        found: bool,
    }
    impl<'ast> Visit<'ast> for Writes<'_> {
        fn visit_expr_assign(&mut self, node: &'ast syn::ExprAssign) {
            self.found |= place_root(&node.left).as_deref() == Some(self.root)
                || assigned_names(&node.left)
                    .iter()
                    .any(|name| name == self.root);
            visit::visit_expr_assign(self, node);
        }
        fn visit_expr_binary(&mut self, node: &'ast syn::ExprBinary) {
            self.found |=
                is_assign_op(&node.op) && place_root(&node.left).as_deref() == Some(self.root);
            visit::visit_expr_binary(self, node);
        }
        fn visit_expr_reference(&mut self, node: &'ast syn::ExprReference) {
            let mut inner = &*node.expr;
            while let syn::Expr::Paren(e) = inner {
                inner = &e.expr;
            }
            self.found |= node.mutability.is_some()
                && matches!(inner, syn::Expr::Path(path) if path.path.is_ident(self.root));
            visit::visit_expr_reference(self, node);
        }
        fn visit_macro(&mut self, node: &'ast syn::Macro) {
            self.found |= has_ident(node.tokens.clone(), self.root);
        }
    }
    let Some(root) = place_root(place) else {
        return true;
    };
    let mut writes = Writes {
        root: &root,
        found: false,
    };
    writes.visit_expr(value);
    writes.found
}

/// The value of an expression that is the word `true` or `false`, in parentheses or not.
pub(super) fn written_bool(expr: &syn::Expr) -> Option<bool> {
    match expr {
        syn::Expr::Paren(e) => written_bool(&e.expr),
        syn::Expr::Group(e) => written_bool(&e.expr),
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Bool(value),
            ..
        }) => Some(value.value),
        _ => None,
    }
}

fn is_literal(expr: &syn::Expr) -> bool {
    match expr {
        syn::Expr::Paren(e) => is_literal(&e.expr),
        syn::Expr::Group(e) => is_literal(&e.expr),
        syn::Expr::Lit(_) => true,
        syn::Expr::Unary(syn::ExprUnary {
            op: syn::UnOp::Neg(_),
            expr,
            ..
        }) => is_literal(expr),
        _ => false,
    }
}

/// The spans of the parts of one parsed expression come in source order. The edits are
/// built on that, so it is checked rather than assumed; no source makes it false.
// tmt:ignore defensive: never false, so no test can make it return false
fn in_order(earlier: usize, later: usize) -> bool {
    earlier <= later // tmt:ignore defensive: as above
}

/// `if let P = e && cond` is a let chain, not a boolean expression: it cannot be wrapped.
fn in_let_chain(expr: &syn::Expr) -> bool {
    match expr {
        syn::Expr::Let(_) => true,
        syn::Expr::Binary(syn::ExprBinary {
            op: syn::BinOp::And(_),
            left,
            right,
            ..
        }) => in_let_chain(left) || matches!(**right, syn::Expr::Let(_)),
        _ => false,
    }
}

/// Macros whose arguments are ordinary expressions separated by commas. Macros that turn
/// their argument into text (`assert!`, `debug_assert!`, `dbg!`, `stringify!`) are left
/// alone: rewriting the argument would change the message a test may expect.
const EXPR_MACROS: [&str; 18] = [
    "assert_eq",
    "assert_ne",
    "debug_assert_eq",
    "debug_assert_ne",
    "vec",
    "format",
    "print",
    "println",
    "eprint",
    "eprintln",
    "write",
    "writeln",
    "panic",
    "unreachable",
    "todo",
    "unimplemented",
    "format_args",
    "matches",
];

fn char_ord(c: char) -> i128 {
    let u = c as u32;
    if u >= 0xE000 {
        (u - 0x800) as i128
    } else {
        u as i128
    }
}

fn int_literal(expr: &syn::Expr) -> Option<i128> {
    match expr {
        syn::Expr::Paren(e) => int_literal(&e.expr),
        syn::Expr::Group(e) => int_literal(&e.expr),
        syn::Expr::Lit(syn::ExprLit { lit, .. }) => match lit {
            syn::Lit::Int(lit) => lit.base10_parse().ok(),
            syn::Lit::Byte(lit) => Some(lit.value() as i128),
            syn::Lit::Char(lit) => Some(char_ord(lit.value())),
            _ => None,
        },
        syn::Expr::Unary(syn::ExprUnary {
            op: syn::UnOp::Neg(_),
            expr,
            ..
        }) => negatable_int_literal(expr).and_then(i128::checked_neg),
        _ => None,
    }
}

fn negatable_int_literal(expr: &syn::Expr) -> Option<i128> {
    match expr {
        syn::Expr::Paren(e) => negatable_int_literal(&e.expr),
        syn::Expr::Group(e) => negatable_int_literal(&e.expr),
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Int(lit),
            ..
        }) => lit.base10_parse().ok(),
        syn::Expr::Unary(syn::ExprUnary {
            op: syn::UnOp::Neg(_),
            expr,
            ..
        }) => negatable_int_literal(expr).and_then(i128::checked_neg),
        _ => None,
    }
}

fn expr_attrs(expr: &syn::Expr) -> &[syn::Attribute] {
    match expr {
        syn::Expr::Array(e) => &e.attrs,
        syn::Expr::Assign(e) => &e.attrs,
        syn::Expr::Async(e) => &e.attrs,
        syn::Expr::Await(e) => &e.attrs,
        syn::Expr::Binary(e) => &e.attrs,
        syn::Expr::Block(e) => &e.attrs,
        syn::Expr::Break(e) => &e.attrs,
        syn::Expr::Call(e) => &e.attrs,
        syn::Expr::Cast(e) => &e.attrs,
        syn::Expr::Closure(e) => &e.attrs,
        syn::Expr::Const(e) => &e.attrs,
        syn::Expr::Continue(e) => &e.attrs,
        syn::Expr::Field(e) => &e.attrs,
        syn::Expr::ForLoop(e) => &e.attrs,
        syn::Expr::Group(e) => &e.attrs,
        syn::Expr::If(e) => &e.attrs,
        syn::Expr::Index(e) => &e.attrs,
        syn::Expr::Infer(e) => &e.attrs,
        syn::Expr::Let(e) => &e.attrs,
        syn::Expr::Lit(e) => &e.attrs,
        syn::Expr::Loop(e) => &e.attrs,
        syn::Expr::Macro(e) => &e.attrs,
        syn::Expr::Match(e) => &e.attrs,
        syn::Expr::MethodCall(e) => &e.attrs,
        syn::Expr::Paren(e) => &e.attrs,
        syn::Expr::Path(e) => &e.attrs,
        syn::Expr::Range(e) => &e.attrs,
        syn::Expr::RawAddr(e) => &e.attrs,
        syn::Expr::Reference(e) => &e.attrs,
        syn::Expr::Repeat(e) => &e.attrs,
        syn::Expr::Return(e) => &e.attrs,
        syn::Expr::Struct(e) => &e.attrs,
        syn::Expr::Try(e) => &e.attrs,
        syn::Expr::TryBlock(e) => &e.attrs,
        syn::Expr::Tuple(e) => &e.attrs,
        syn::Expr::Unary(e) => &e.attrs,
        syn::Expr::Unsafe(e) => &e.attrs,
        syn::Expr::While(e) => &e.attrs,
        syn::Expr::Yield(e) => &e.attrs,
        _ => &[],
    }
}

/// Whether an expression (or its leftmost place/receiver where `syn` attaches statement
/// attributes such as `#[cfg(feature = "x")] x += 1;` or `#[cfg(..)] (a, b) = (1, 2);`)
/// carries a conditional compilation or skip attribute that could erase the expression
/// and leave an empty statement guard.
fn has_conditional_or_skip_attr(expr: &syn::Expr) -> bool {
    let attrs_block = |attrs: &[syn::Attribute]| {
        is_test_only(attrs)
            || is_skipped(attrs)
            || attrs
                .iter()
                .any(|attr| attr.path().is_ident("cfg") || attr.path().is_ident("cfg_attr"))
    };
    if attrs_block(expr_attrs(expr)) {
        return true;
    }
    match expr {
        syn::Expr::Field(e) => has_conditional_or_skip_attr(&e.base),
        syn::Expr::Index(e) => has_conditional_or_skip_attr(&e.expr),
        syn::Expr::Unary(e) => has_conditional_or_skip_attr(&e.expr),
        syn::Expr::Paren(e) => has_conditional_or_skip_attr(&e.expr),
        syn::Expr::Group(e) => has_conditional_or_skip_attr(&e.expr),
        syn::Expr::Call(e) => has_conditional_or_skip_attr(&e.func),
        syn::Expr::MethodCall(e) => has_conditional_or_skip_attr(&e.receiver),
        _ => false,
    }
}

/// Whether an expression, or the statement it starts, is marked `#[cfg(test)]` (or
/// otherwise only built for tests) or `#[mutants::skip]`. The parser hands the attributes
/// of an expression statement to the expression at its left end (`#[cfg(test)] x += 1;`
/// marks `x`), so the left end is looked at too; an attribute in any of these places is
/// one of the statement's, as attributes on expressions are not stable Rust.
fn marked_test_only_or_skipped(expr: &syn::Expr) -> bool {
    let attrs = expr_attrs(expr);
    if is_test_only(attrs) || is_skipped(attrs) {
        return true;
    }
    match expr {
        syn::Expr::Binary(e) => marked_test_only_or_skipped(&e.left),
        syn::Expr::Assign(e) => marked_test_only_or_skipped(&e.left),
        syn::Expr::Field(e) => marked_test_only_or_skipped(&e.base),
        syn::Expr::Index(e) => marked_test_only_or_skipped(&e.expr),
        syn::Expr::Call(e) => marked_test_only_or_skipped(&e.func),
        syn::Expr::MethodCall(e) => marked_test_only_or_skipped(&e.receiver),
        syn::Expr::Cast(e) => marked_test_only_or_skipped(&e.expr),
        syn::Expr::Try(e) => marked_test_only_or_skipped(&e.expr),
        syn::Expr::Await(e) => marked_test_only_or_skipped(&e.base),
        syn::Expr::Range(syn::ExprRange {
            start: Some(start), ..
        }) => marked_test_only_or_skipped(start),
        _ => false,
    }
}

/// Statements whose removal is a plausible bug: a forgotten call, check or update.
fn deletable(expr: &syn::Expr) -> bool {
    match expr {
        syn::Expr::Call(e) => e.attrs.is_empty() && !is_capacity_hint_reserve_call(e),
        syn::Expr::MethodCall(e) => e.attrs.is_empty() && !is_capacity_hint_reserve_stmt(e),
        syn::Expr::Assign(e) => e.attrs.is_empty() && !has_conditional_or_skip_attr(&e.left),
        // An attribute in front of `a += 1` belongs to `a`, never to the operation.
        // Allow harmless lint attributes (`#[allow(..)]`), but never wrap `#[cfg(..)]`
        // or `#[mutants::skip]` whose removal would leave an empty statement guard.
        syn::Expr::Binary(e) => {
            is_assign_op(&e.op) && e.attrs.is_empty() && !has_conditional_or_skip_attr(&e.left)
        }
        syn::Expr::Try(e) => e.attrs.is_empty() && deletable_call(&e.expr),
        syn::Expr::Await(e) => e.attrs.is_empty() && deletable_call(&e.base),
        _ => false,
    }
}

/// Whether the receiver of a `last()` is written as an iterator: a call of one of the
/// methods of the standard library that make or adapt one. `Iterator::last` takes the
/// iterator itself, which a probe that only borrows its receiver could not give it.
fn yields_iterator(receiver: &syn::Expr) -> bool {
    const MAKERS: &[&str] = &[
        "iter",
        "iter_mut",
        "into_iter",
        "chars",
        "char_indices",
        "bytes",
        "lines",
        "keys",
        "values",
        "values_mut",
        "into_keys",
        "into_values",
        "drain",
        "windows",
        "chunks",
        "chunks_exact",
        "rchunks",
        "split",
        "rsplit",
        "splitn",
        "rsplitn",
        "split_terminator",
        "split_whitespace",
        "split_ascii_whitespace",
        "split_inclusive",
        "matches",
        "match_indices",
        "components",
        "ancestors",
        "range",
        "map",
        "filter",
        "filter_map",
        "flat_map",
        "flatten",
        "rev",
        "skip",
        "skip_while",
        "take",
        "take_while",
        "step_by",
        "zip",
        "chain",
        "enumerate",
        "peekable",
        "cloned",
        "copied",
        "inspect",
        "scan",
        "fuse",
        "by_ref",
        "map_while",
        "cycle",
        "args",
        "encode_utf16",
    ];
    match receiver {
        syn::Expr::Paren(e) => yields_iterator(&e.expr),
        syn::Expr::Group(e) => yields_iterator(&e.expr),
        syn::Expr::MethodCall(e) => MAKERS.contains(&e.method.to_string().as_str()),
        syn::Expr::Range(_) => true,
        _ => false,
    }
}

/// The name of a receiver that is a variable, with or without parentheses around it.
/// A name that starts with a capital is taken for a constant, which is a new value each
/// time it is named.
pub(super) fn variable_name(receiver: &str) -> Option<String> {
    let mut expr = &syn::parse_str::<syn::Expr>(receiver).ok()?;
    while let syn::Expr::Paren(inner) = expr {
        if !inner.attrs.is_empty() {
            return None;
        }
        expr = &inner.expr;
    }
    let syn::Expr::Path(path) = expr else {
        return None;
    };
    if path.qself.is_some() || !path.attrs.is_empty() {
        return None;
    }
    let name = path.path.get_ident()?.to_string();
    let first = name.trim_start_matches("r#").chars().next()?;
    (!first.is_uppercase()).then_some(name)
}

/// Standard library and common ecosystem collection type names whose `with_capacity`,
/// `with_capacity_and_hasher`, `reserve`, and `reserve_exact` calls take a non-functional
/// capacity hint.
const CAPACITY_HINT_TYPES: &[&str] = &[
    "Vec",
    "String",
    "VecDeque",
    "BinaryHeap",
    "HashMap",
    "HashSet",
    "OsString",
    "PathBuf",
    "CString",
    "BytesMut",
    "SmallVec",
    "IndexMap",
    "IndexSet",
];

fn is_standard_capacity_path(path: &syn::Path) -> bool {
    let len = path.segments.len();
    if len < 2 {
        return false;
    }
    let ty = path.segments[len - 2].ident.to_string();
    if !CAPACITY_HINT_TYPES.contains(&ty.as_str()) {
        return false;
    }
    // Reject local module prefixes like `domain::Vec::with_capacity` while allowing
    // unqualified `Vec::...` and standard-library paths (`std::...`, `alloc::...`, `core::...`).
    if len > 2 {
        let root = path.segments[0].ident.to_string();
        if !matches!(root.as_str(), "std" | "alloc" | "core") {
            return false;
        }
    }
    true
}

fn is_plain_mut_place(expr: &syn::Expr) -> bool {
    match expr {
        syn::Expr::Paren(e) => is_plain_mut_place(&e.expr),
        syn::Expr::Group(e) => is_plain_mut_place(&e.expr),
        syn::Expr::Reference(e) => is_plain_place(&e.expr),
        other => is_plain_place(other),
    }
}

/// A capacity hint's argument (`Vec::with_capacity(n * 2)`, `v.reserve(extra)`) made of
/// literals, places and arithmetic and a list of read-only methods, with no assignment.
///
/// Soundness: a hint with such an argument is not mutated and its statement is not
/// deleted, as the mutant could only change how much is allocated. A dereference is
/// allowed (a `Deref` with an effect is not assumed); a wrong answer only leaves out a
/// mutant, it never claims one survives.
fn is_pure_capacity_expr(expr: &syn::Expr) -> bool {
    const PURE_CAP_METHODS: &[&str] = &[
        "len",
        "capacity",
        "div_ceil",
        "saturating_add",
        "saturating_sub",
        "saturating_mul",
        "wrapping_add",
        "wrapping_sub",
        "wrapping_mul",
        "max",
        "min",
        "clamp",
        "next_power_of_two",
        "count_ones",
        "count_zeros",
    ];
    match expr {
        syn::Expr::Lit(_) | syn::Expr::Path(_) => true,
        syn::Expr::Paren(e) => is_pure_capacity_expr(&e.expr),
        syn::Expr::Group(e) => is_pure_capacity_expr(&e.expr),
        syn::Expr::Field(e) => is_pure_capacity_expr(&e.base),
        syn::Expr::Cast(e) => is_pure_capacity_expr(&e.expr),
        syn::Expr::Reference(e) => e.mutability.is_none() && is_pure_capacity_expr(&e.expr),
        syn::Expr::Unary(e) => is_pure_capacity_expr(&e.expr),
        syn::Expr::Binary(e) => {
            !is_assign_op(&e.op)
                && is_pure_capacity_expr(&e.left)
                && is_pure_capacity_expr(&e.right)
        }
        syn::Expr::MethodCall(e) => {
            PURE_CAP_METHODS.contains(&e.method.to_string().as_str())
                && is_pure_capacity_expr(&e.receiver)
                && e.args.iter().all(is_pure_capacity_expr)
        }
        _ => false,
    }
}

fn is_capacity_hint_method(node: &syn::ExprMethodCall) -> bool {
    // Only `reserve_exact` is unambiguous as a collection capacity hint on arbitrary
    // receivers; `reserve` is common on domain types (e.g. `account.reserve(amount)`).
    node.args.len() == 1 && node.method == "reserve_exact" && is_pure_capacity_expr(&node.args[0])
}

/// Returns the argument index of a standard capacity-hint associated call
/// (e.g. `Vec::with_capacity(n)`, `HashMap::with_capacity_and_hasher(n, hasher)`,
/// `Vec::reserve(&mut v, n)`, `Vec::reserve_exact(&mut v, n)`) when the capacity
/// argument itself is a pure capacity expression.
fn capacity_hint_arg_index(node: &syn::ExprCall) -> Option<usize> {
    let mut func = &*node.func;
    while let syn::Expr::Paren(syn::ExprParen { expr, .. })
    | syn::Expr::Group(syn::ExprGroup { expr, .. }) = func
    {
        func = expr;
    }
    let syn::Expr::Path(path) = func else {
        return None;
    };
    if !is_standard_capacity_path(&path.path) {
        return None;
    }
    let method = path.path.segments.last()?.ident.to_string();
    let idx = match (method.as_str(), node.args.len()) {
        ("with_capacity", 1) | ("with_capacity_and_hasher", 2) => 0,
        ("reserve" | "reserve_exact", 2) => 1,
        _ => return None,
    };
    is_pure_capacity_expr(&node.args[idx]).then_some(idx)
}

fn is_capacity_hint_reserve_call(node: &syn::ExprCall) -> bool {
    let mut func = &*node.func;
    while let syn::Expr::Paren(syn::ExprParen { expr, .. })
    | syn::Expr::Group(syn::ExprGroup { expr, .. }) = func
    {
        func = expr;
    }
    let syn::Expr::Path(path) = func else {
        return false;
    };
    if !is_standard_capacity_path(&path.path) || node.args.len() != 2 {
        return false;
    }
    let Some(method) = path.path.segments.last().map(|s| s.ident.to_string()) else {
        return false;
    };
    matches!(method.as_str(), "reserve" | "reserve_exact")
        && is_plain_mut_place(&node.args[0])
        && is_pure_capacity_expr(&node.args[1])
}

fn is_capacity_hint_reserve_stmt(node: &syn::ExprMethodCall) -> bool {
    is_capacity_hint_method(node) && is_plain_place(&node.receiver)
}

fn deletable_call(expr: &syn::Expr) -> bool {
    match expr {
        syn::Expr::Call(call) => !is_capacity_hint_reserve_call(call),
        syn::Expr::MethodCall(call) => !is_capacity_hint_reserve_stmt(call),
        syn::Expr::Await(e) => deletable_call(&e.base),
        _ => false,
    }
}

pub(super) fn has_ident(tokens: TokenStream, name: &str) -> bool {
    tokens.into_iter().any(|tree| match tree {
        TokenTree::Ident(ident) => ident == name,
        TokenTree::Group(group) => has_ident(group.stream(), name),
        _ => false,
    })
}

impl<'ast> Visit<'ast> for Finder<'_> {
    fn visit_attribute(&mut self, _: &'ast syn::Attribute) {}
    fn visit_local(&mut self, node: &'ast syn::Local) {
        // A `let` that may not be built leaves its names as they were, except that one
        // without a value may be the declaration the later code sees (see `visit_block`).
        let conditional =
            has_cfg_attr(&node.attrs) || is_test_only(&node.attrs) || is_skipped(&node.attrs);
        if conditional {
            let mut names = Vec::new();
            collect_pat_idents(&node.pat, &mut names);
            let before: Vec<bool> = names
                .iter()
                .map(|name| self.may_be_uninitialized(name))
                .collect();
            if !is_test_only(&node.attrs) && !is_skipped(&node.attrs) {
                visit::visit_local(self, node);
                self.bind_pat_unknown(&node.pat);
            }
            for (name, was) in names.into_iter().zip(before) {
                self.set_initialized(name, was || node.init.is_none());
            }
            return;
        }
        {
            visit::visit_local(self, node);
            // Evaluate initializer float/non-negativity BEFORE binding `node.pat` so
            // same-name rebindings like `let x = x;` still see the outer binding.
            let init_float_kind = node.init.as_ref().map_or(StaticFloatKind::Other, |init| {
                if self.is_statically_non_negative(&init.expr) {
                    StaticFloatKind::NonNegativeFloat
                } else if self.is_known_primitive_float(&init.expr) {
                    StaticFloatKind::Float
                } else {
                    StaticFloatKind::Other
                }
            });
            match &node.pat {
                syn::Pat::Type(typed) => self.bind_pat_with_type(&typed.pat, &typed.ty),
                syn::Pat::Ident(ident) => {
                    let inferred = node
                        .init
                        .as_ref()
                        .and_then(|init| self.infer_init_local_type(&init.expr));
                    let name = ident.ident.to_string();
                    self.bind_type(name.clone(), inferred);
                    if let Some(init) = &node.init
                        && matches!(strip_parens_ref(&init.expr), syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Int(value), .. }) if value.suffix() == "usize")
                        && let Some(binding) = self
                            .type_scopes
                            .last_mut()
                            .and_then(|scope| scope.get_mut(&name))
                    {
                        binding.is_usize = true;
                    }
                    if let Some((_, subpat)) = &ident.subpat {
                        self.bind_pat_unknown(subpat);
                    }
                }
                syn::Pat::Slice(slice) => {
                    let elem_ty = node
                        .init
                        .as_ref()
                        .and_then(|init| self.infer_init_local_type(&init.expr))
                        .and_then(|ty| match ty {
                            LocalBitType::SliceOf(elem) => Some(LocalBitType::Value(elem)),
                            LocalBitType::Value(_) => None,
                        });
                    if let Some(elem_ty) = elem_ty {
                        for elem in &slice.elems {
                            if let syn::Pat::Ident(ident) = elem {
                                self.bind_type(ident.ident.to_string(), Some(elem_ty));
                                if let Some((_, subpat)) = &ident.subpat {
                                    self.bind_pat_unknown(subpat);
                                }
                            } else {
                                self.bind_pat_unknown(elem);
                            }
                        }
                    } else {
                        self.bind_pat_unknown(&node.pat);
                    }
                }
                _ => self.bind_pat_unknown(&node.pat),
            }
            // Record static non-negativity for simple immutable `let x = expr;` or `let x: T = expr;`.
            let simple_immut_ident = match &node.pat {
                syn::Pat::Ident(ident)
                    if ident.mutability.is_none()
                        && ident.by_ref.is_none()
                        && ident.subpat.is_none() =>
                {
                    Some(ident.ident.to_string())
                }
                syn::Pat::Type(typed) => match typed.pat.as_ref() {
                    syn::Pat::Ident(ident)
                        if ident.mutability.is_none()
                            && ident.by_ref.is_none()
                            && ident.subpat.is_none() =>
                    {
                        Some(ident.ident.to_string())
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some(name) = simple_immut_ident
                && init_float_kind != StaticFloatKind::Other
            {
                self.bind_float_kind(name, init_float_kind);
            }
            if node.init.is_none() {
                let mut names = Vec::new();
                collect_pat_idents(&node.pat, &mut names);
                for name in names {
                    self.set_initialized(name, true);
                }
            }
        }
    }
    fn visit_pat(&mut self, node: &'ast syn::Pat) {
        if let syn::Pat::Type(binding) = node {
            self.visit_type(&binding.ty);
        }
    }
    fn visit_type_macro(&mut self, _: &'ast syn::TypeMacro) {}
    fn visit_type_array(&mut self, node: &'ast syn::TypeArray) {
        self.visit_type(&node.elem);
        self.constant(&[], &node.len);
    }
    fn visit_const_param(&mut self, node: &'ast syn::ConstParam) {
        self.visit_type(&node.ty);
        if let Some(default) = &node.default {
            self.constant(&node.attrs, default);
        }
    }
    fn visit_generic_argument(&mut self, node: &'ast syn::GenericArgument) {
        match node {
            syn::GenericArgument::Const(value) => self.constant(&[], value),
            _ => visit::visit_generic_argument(self, node),
        }
    }
    fn visit_variant(&mut self, node: &'ast syn::Variant) {
        if !is_test_only(&node.attrs) && !is_skipped(&node.attrs) {
            self.visit_fields(&node.fields);
            if let Some((_, value)) = &node.discriminant {
                self.constant(&[], value);
            }
        }
    }
    fn visit_file(&mut self, node: &'ast syn::File) {
        if !is_test_only(&node.attrs) && !is_skipped(&node.attrs) {
            self.push_type_scope();
            self.seed_item_constants(&node.items);
            visit::visit_file(self, node);
            self.pop_type_scope();
        }
    }
    fn visit_item_enum(&mut self, node: &'ast syn::ItemEnum) {
        if !is_test_only(&node.attrs) && !is_skipped(&node.attrs) {
            visit::visit_item_enum(self, node);
        }
    }
    fn visit_item_struct(&mut self, node: &'ast syn::ItemStruct) {
        if !is_test_only(&node.attrs) && !is_skipped(&node.attrs) {
            visit::visit_item_struct(self, node);
        }
    }
    fn visit_item_union(&mut self, node: &'ast syn::ItemUnion) {
        if !is_test_only(&node.attrs) && !is_skipped(&node.attrs) {
            visit::visit_item_union(self, node);
        }
    }
    fn visit_item_trait(&mut self, node: &'ast syn::ItemTrait) {
        if !is_test_only(&node.attrs) && !is_skipped(&node.attrs) {
            // `Self` in a trait written within a method is not that of the method.
            let outer = std::mem::take(&mut self.associated_types);
            let outer_context = std::mem::replace(&mut self.context, fixed::Context::of_trait());
            visit::visit_item_trait(self, node);
            self.context = outer_context;
            self.associated_types = outer;
        }
    }
    fn visit_item_type(&mut self, node: &'ast syn::ItemType) {
        if !is_test_only(&node.attrs) && !is_skipped(&node.attrs) {
            visit::visit_item_type(self, node);
        }
    }
    fn visit_field(&mut self, node: &'ast syn::Field) {
        if !is_test_only(&node.attrs) && !is_skipped(&node.attrs) {
            visit::visit_field(self, node);
        }
    }
    fn visit_impl_item_type(&mut self, node: &'ast syn::ImplItemType) {
        if !is_test_only(&node.attrs) && !is_skipped(&node.attrs) {
            visit::visit_impl_item_type(self, node);
        }
    }
    fn visit_trait_item_type(&mut self, node: &'ast syn::TraitItemType) {
        if !is_test_only(&node.attrs) && !is_skipped(&node.attrs) {
            visit::visit_trait_item_type(self, node);
        }
    }
    fn visit_item_const(&mut self, node: &'ast syn::ItemConst) {
        self.typed_constant(&node.attrs, &node.ty, Some(&node.expr));
    }
    fn visit_item_static(&mut self, node: &'ast syn::ItemStatic) {
        self.typed_constant(&node.attrs, &node.ty, Some(&node.expr));
    }
    fn visit_impl_item_const(&mut self, node: &'ast syn::ImplItemConst) {
        self.typed_constant(&node.attrs, &node.ty, Some(&node.expr));
    }
    fn visit_trait_item_const(&mut self, node: &'ast syn::TraitItemConst) {
        self.typed_constant(
            &node.attrs,
            &node.ty,
            node.default.as_ref().map(|(_, value)| value),
        );
    }
    fn visit_expr_const(&mut self, node: &'ast syn::ExprConst) {
        if !is_test_only(&node.attrs) && !is_skipped(&node.attrs) {
            self.const_depth += 1;
            self.visit_block(&node.block);
            self.const_depth -= 1;
        }
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        let Some(name) = node.path.segments.last().map(|s| s.ident.to_string()) else {
            return;
        };
        if !EXPR_MACROS.contains(&name.as_str()) || self.local_macros.contains(&name) {
            return;
        }
        if name == "matches" {
            // matches!(expr, pattern): only the scrutinee is an expression.
            let scrutinee = node.parse_body_with(|input: syn::parse::ParseStream| {
                let expr: syn::Expr = input.parse()?;
                input.parse::<proc_macro2::TokenStream>()?;
                Ok(expr)
            });
            if let Ok(expr) = scrutinee {
                self.visit_expr(&expr);
            }
            return;
        }
        type Args = syn::punctuated::Punctuated<syn::Expr, syn::Token![,]>;
        // `vec![x; n]`, named format arguments with odd syntax and the like do not parse
        // as a plain argument list: skipped.
        if let Ok(args) = node.parse_body_with(Args::parse_terminated) {
            for arg in &args {
                // `name = value` in a format string parses as an assignment; nothing
                // treats it as one here, and only its value holds sites.
                self.visit_expr(arg);
            }
        }
    }

    fn visit_expr_repeat(&mut self, node: &'ast syn::ExprRepeat) {
        self.visit_expr(&node.expr);
        self.constant(&node.attrs, &node.len);
    }

    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        // The file of a module that is not analysed is left alone as a whole.
        if is_test_only(&node.attrs) || is_skipped(&node.attrs) {
            if node.content.is_none() {
                let path = node.attrs.iter().find_map(|attr| match &attr.meta {
                    syn::Meta::NameValue(nv) if nv.path.is_ident("path") => match &nv.value {
                        syn::Expr::Lit(syn::ExprLit {
                            lit: syn::Lit::Str(s),
                            ..
                        }) => Some(s.value()),
                        _ => None,
                    },
                    _ => None,
                });
                self.found.test_modules.push(TestModule {
                    name: node.ident.to_string(),
                    path,
                });
            }
            return;
        }
        if let Some((_, items)) = &node.content {
            // An inline module starts a fresh item namespace: it does not implicitly
            // inherit parent-module constants without an explicit `use`.
            let saved = std::mem::replace(&mut self.type_scopes, vec![HashMap::new()]);
            let saved_nn = std::mem::replace(&mut self.non_negative_scopes, vec![HashMap::new()]);
            self.seed_item_constants(items);
            visit::visit_item_mod(self, node);
            self.type_scopes = saved;
            self.non_negative_scopes = saved_nn;
        } else {
            visit::visit_item_mod(self, node);
        }
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if !is_test_only(&node.attrs) && !is_skipped(&node.attrs) {
            // Nothing in a `const fn` can ask at run time which mutant is on.
            let constant = node.sig.constness.is_some() as usize;
            let prev_in_loop = self.in_loop;
            let prev_unit_break = self.loop_allows_unit_break;
            self.in_loop = false;
            self.loop_allows_unit_break = false;
            let outer_const_depth = std::mem::replace(&mut self.const_depth, constant);
            self.function_sites(&node.attrs, &node.sig, &node.block);
            self.push_type_scope();
            self.bind_sig_inputs(&node.sig);
            let context = self.context.within(&node.sig);
            let outer_context = std::mem::replace(&mut self.context, context);
            visit::visit_item_fn(self, node);
            self.context = outer_context;
            self.pop_type_scope();
            self.const_depth = outer_const_depth;
            self.in_loop = prev_in_loop;
            self.loop_allows_unit_break = prev_unit_break;
        }
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        if !is_test_only(&node.attrs) && !is_skipped(&node.attrs) {
            // Nothing in a `const fn` can ask at run time which mutant is on.
            let constant = node.sig.constness.is_some() as usize;
            let prev_in_loop = self.in_loop;
            let prev_unit_break = self.loop_allows_unit_break;
            self.in_loop = false;
            self.loop_allows_unit_break = false;
            let outer_const_depth = std::mem::replace(&mut self.const_depth, constant);
            self.function_sites(&node.attrs, &node.sig, &node.block);
            self.push_type_scope();
            self.bind_sig_inputs(&node.sig);
            let context = self.context.within(&node.sig);
            let outer_context = std::mem::replace(&mut self.context, context);
            visit::visit_impl_item_fn(self, node);
            self.context = outer_context;
            self.pop_type_scope();
            self.const_depth = outer_const_depth;
            self.in_loop = prev_in_loop;
            self.loop_allows_unit_break = prev_unit_break;
        }
    }

    fn visit_trait_item_fn(&mut self, node: &'ast syn::TraitItemFn) {
        if !is_test_only(&node.attrs) && !is_skipped(&node.attrs) {
            let constant = node.sig.constness.is_some() as usize;
            let prev_in_loop = self.in_loop;
            let prev_unit_break = self.loop_allows_unit_break;
            self.in_loop = false;
            self.loop_allows_unit_break = false;
            let outer_const_depth = std::mem::replace(&mut self.const_depth, constant);
            if let Some(body) = &node.default {
                self.function_sites(&node.attrs, &node.sig, body);
            }
            self.push_type_scope();
            self.bind_sig_inputs(&node.sig);
            let context = self.context.within(&node.sig);
            let outer_context = std::mem::replace(&mut self.context, context);
            visit::visit_trait_item_fn(self, node);
            self.context = outer_context;
            self.pop_type_scope();
            self.const_depth = outer_const_depth;
            self.in_loop = prev_in_loop;
            self.loop_allows_unit_break = prev_unit_break;
        }
    }

    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        if !is_test_only(&node.attrs) && !is_skipped(&node.attrs) {
            // The allocator runs while the runtime allocates, and a probe there would be
            // entered from inside the runtime (it stands aside then, so that what the
            // tests show of the site would depend on who allocated). Like the code of a
            // `const fn`, the code of a global allocator is mutated by building.
            let allocator = self.allocators.is_allocator_impl(node) as usize;
            self.allocator_depth += allocator;
            let own = associated_types(&node.items);
            let outer = std::mem::replace(&mut self.associated_types, own);
            let context = fixed::Context::of_impl(node);
            let outer_context = std::mem::replace(&mut self.context, context);
            visit::visit_item_impl(self, node);
            self.context = outer_context;
            self.associated_types = outer;
            self.allocator_depth -= allocator;
        }
    }

    fn visit_expr_closure(&mut self, node: &'ast syn::ExprClosure) {
        if node.constness.is_none() {
            // The body of a closure runs when it is called, even one written in the value
            // of a `static` (`LazyLock::new(|| ..)`); but see `has_allocator`.
            let outer_const_depth = if self.has_allocator {
                self.const_depth
            } else {
                std::mem::take(&mut self.const_depth)
            };
            self.note_whole_assignment(&node.body);
            let prev_in_loop = self.in_loop;
            let prev_unit_break = self.loop_allows_unit_break;
            self.in_loop = false;
            self.loop_allows_unit_break = false;
            self.push_type_scope();
            for pat in &node.inputs {
                if let syn::Pat::Type(typed) = pat {
                    self.bind_pat_with_type(&typed.pat, &typed.ty);
                } else {
                    self.bind_pat_unknown(pat);
                }
            }
            visit::visit_expr_closure(self, node);
            self.pop_type_scope();
            self.in_loop = prev_in_loop;
            self.loop_allows_unit_break = prev_unit_break;
            self.const_depth = outer_const_depth;
        }
    }

    fn visit_expr_async(&mut self, node: &'ast syn::ExprAsync) {
        // An `async` block runs when its future is polled.
        let outer_const_depth = if self.has_allocator {
            self.const_depth
        } else {
            std::mem::take(&mut self.const_depth)
        };
        let prev_in_loop = self.in_loop;
        let prev_unit_break = self.loop_allows_unit_break;
        self.in_loop = false;
        self.loop_allows_unit_break = false;
        visit::visit_expr_async(self, node);
        self.in_loop = prev_in_loop;
        self.loop_allows_unit_break = prev_unit_break;
        self.const_depth = outer_const_depth;
    }

    fn visit_stmt(&mut self, node: &'ast syn::Stmt) {
        // A statement only a test build has, or one marked to be left alone, is left alone
        // as a whole: a block, an `if`, a call.
        let marked = match node {
            syn::Stmt::Expr(expr, _) => marked_test_only_or_skipped(expr),
            syn::Stmt::Macro(mac) => is_test_only(&mac.attrs) || is_skipped(&mac.attrs),
            syn::Stmt::Local(_) | syn::Stmt::Item(_) => false,
        };
        if !marked {
            visit::visit_stmt(self, node);
            // Past a statement that reads a variable where it always runs, the variable
            // was given a value.
            let read: Vec<String> = self
                .deferred_scopes
                .iter()
                .flatten()
                .filter(|(name, uninitialized)| **uninitialized && stmt_settles(node, name))
                .map(|(name, _)| name.clone())
                .collect();
            for name in read {
                if self.may_be_uninitialized(&name) {
                    self.set_initialized(name, false);
                }
            }
            // Past an assignment written straight in a block, the variable has a value
            // for the rest of the block.
            if let syn::Stmt::Expr(syn::Expr::Assign(assign), _) = node
                && !is_conditional_assignment(assign)
            {
                for name in assigned_names(&assign.left) {
                    self.set_initialized(name, false);
                }
            }
        }
    }

    fn visit_expr(&mut self, node: &'ast syn::Expr) {
        let attrs = expr_attrs(node);
        if !is_test_only(attrs) && !is_skipped(attrs) {
            visit::visit_expr(self, node);
        }
    }

    fn visit_block(&mut self, node: &'ast syn::Block) {
        for stmt in &node.stmts {
            if let syn::Stmt::Expr(expr, _) = stmt {
                self.note_whole_assignment(expr);
            }
        }
        // Which variables declared without a value may still be without one, statement
        // by statement, as `visit_local` and `visit_stmt` will find them.
        let mut uninitialized: HashMap<String, bool> = HashMap::new();
        // Where in the block each of its own variables was declared last.
        let mut declared: HashMap<String, usize> = HashMap::new();
        for (index, stmt) in node.stmts.iter().enumerate() {
            match stmt {
                syn::Stmt::Local(local) => {
                    let mut names = Vec::new();
                    collect_pat_idents(&local.pat, &mut names);
                    // A `let` under `cfg` (or for tests only) may be the one that is
                    // built: one without a value counts. One with a value only counts
                    // when it is built for sure.
                    let conditional = has_cfg_attr(&local.attrs)
                        || is_test_only(&local.attrs)
                        || is_skipped(&local.attrs);
                    for name in names {
                        declared.insert(name.clone(), index);
                        if local.init.is_none() {
                            uninitialized.insert(name, true);
                        } else if !conditional {
                            uninitialized.insert(name, false);
                        }
                    }
                    continue;
                }
                syn::Stmt::Expr(syn::Expr::Assign(assign), _)
                    if !marked_test_only_or_skipped(&assign.left) =>
                {
                    let names = assigned_names(&assign.left);
                    // A variable that this statement, or one before it in the block (since
                    // the variable was declared), reads has its value already: this is
                    // then an assignment like any other.
                    let initializes = names.iter().any(|name| {
                        let since = declared.get(name).map_or(0, |at| at + 1);
                        uninitialized
                            .get(name)
                            .copied()
                            .unwrap_or_else(|| self.may_be_uninitialized(name))
                            && !node.stmts[since..=index]
                                .iter()
                                .any(|earlier| stmt_settles(earlier, name))
                    });
                    // An assignment under `cfg` may be left out of the build.
                    if !is_conditional_assignment(assign) {
                        for name in names {
                            uninitialized.insert(name, false);
                        }
                    }
                    // Without the assignment that gives a variable its value, a later use
                    // does not compile: the compiler would blame an unrelated site.
                    if initializes {
                        continue;
                    }
                }
                _ => {}
            }
            if let syn::Stmt::Expr(expr, Some(semi)) = stmt
                && !marked_test_only_or_skipped(expr)
                && deletable(expr)
                && let (Some((start, _)), Some((_, end))) =
                    (self.range(expr.span()), self.range(semi.span()))
                && in_order(start, end)
            {
                self.push(SiteKind::Stmt, start, end, expr.span());
            }
        }
        self.push_type_scope();
        for stmt in &node.stmts {
            if let syn::Stmt::Item(item) = stmt {
                self.seed_item_constants(std::slice::from_ref(item));
            }
        }
        visit::visit_block(self, node);
        self.pop_type_scope();
    }

    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        if let Some(skip_arg) = capacity_hint_arg_index(node) {
            self.visit_expr(&node.func);
            for (index, arg) in node.args.iter().enumerate() {
                if index != skip_arg {
                    self.visit_expr(arg);
                }
            }
            return;
        }
        visit::visit_expr_call(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        if is_capacity_hint_method(node) {
            self.visit_expr(&node.receiver);
            return;
        }
        let name = node.method.to_string();
        if (name == "max" || name == "min")
            && node.args.len() == 1
            && node.turbofish.is_none()
            && node.attrs.is_empty()
            && let (
                Some((start, receiver_end)),
                Some((argument_start, argument_end)),
                Some((_, end)),
            ) = (
                self.range(node.receiver.span()),
                self.range(node.args[0].span()),
                self.range(node.paren_token.span.close()),
            )
            && in_order(receiver_end, argument_start)
            && in_order(argument_end, end)
        {
            let kind = SiteKind::MinMax {
                max: name == "max",
                receiver: self.source[start..receiver_end].to_string(),
                argument: self.source[argument_start..argument_end].to_string(),
                call: (receiver_end, argument_start),
                close: (argument_end, end),
            };
            self.push(kind, start, end, node.receiver.span());
        }
        if (name == "first" || name == "last")
            && node.args.is_empty()
            && node.turbofish.is_none()
            && node.attrs.is_empty()
            && !(name == "last" && yields_iterator(&node.receiver))
            && let (Some((start, receiver_end)), Some(method), Some((_, end))) = (
                self.range(node.receiver.span()),
                self.range(node.method.span()),
                self.range(node.paren_token.span.close()),
            )
            && in_order(receiver_end, method.0)
            && in_order(method.1, end)
        {
            let kind = SiteKind::SliceEnd {
                first: name == "first",
                receiver: self.source[start..receiver_end].to_string(),
                call: (receiver_end, end),
                method,
            };
            self.push(kind, start, end, node.receiver.span());
        }
        if (name == "starts_with" || name == "ends_with")
            && node.args.len() == 1
            && node.turbofish.is_none()
            && node.attrs.is_empty()
            && let (
                Some((start, receiver_end)),
                Some(method),
                Some((pat_start, pat_end)),
                Some((_, end)),
            ) = (
                self.range(node.receiver.span()),
                self.range(node.method.span()),
                self.range(node.args[0].span()),
                self.range(node.paren_token.span.close()),
            )
            && in_order(receiver_end, method.0)
            && in_order(method.1, pat_start)
            && in_order(pat_end, end)
        {
            let kind = SiteKind::StrAffix {
                starts: name == "starts_with",
                receiver: self.source[start..receiver_end].to_string(),
                pattern: self.source[pat_start..pat_end].to_string(),
                call: (receiver_end, pat_start),
                close: (pat_end, end),
                method,
            };
            self.push(kind, start, end, node.receiver.span());
        }
        if ((name == "replace" && node.args.len() == 2)
            || (name == "replacen" && node.args.len() == 3 && is_int_one(&node.args[2])))
            && node.turbofish.is_none()
            && node.attrs.is_empty()
            && let (
                Some((start, receiver_end)),
                Some(method),
                Some((from_start, from_end)),
                Some((to_start, to_end)),
                Some((_, end)),
            ) = (
                self.range(node.receiver.span()),
                self.range(node.method.span()),
                self.range(node.args[0].span()),
                self.range(node.args[1].span()),
                self.range(node.paren_token.span.close()),
            )
            && in_order(receiver_end, method.0)
            && in_order(method.1, from_start)
            && in_order(from_end, to_start)
            && in_order(to_end, end)
        {
            let kind = SiteKind::StrReplace {
                replace_all: name == "replace",
                receiver: self.source[start..receiver_end].to_string(),
                from: self.source[from_start..from_end].to_string(),
                to: self.source[to_start..to_end].to_string(),
                call: (receiver_end, from_start),
                comma: (from_end, to_start),
                close: (to_end, end),
                method,
            };
            self.push(kind, start, end, node.receiver.span());
        }
        if name == "clamp"
            && node.args.len() == 2
            && node.turbofish.is_none()
            && node.attrs.is_empty()
            && let (
                Some((start, receiver_end)),
                Some((low_start, low_end)),
                Some((high_start, high_end)),
                Some((_, end)),
            ) = (
                self.range(node.receiver.span()),
                self.range(node.args[0].span()),
                self.range(node.args[1].span()),
                self.range(node.paren_token.span.close()),
            )
            && in_order(receiver_end, low_start)
            && in_order(low_end, high_start)
            && in_order(high_end, end)
        {
            let kind = SiteKind::Clamp {
                receiver: self.source[start..receiver_end].to_string(),
                low: self.source[low_start..low_end].to_string(),
                high: self.source[high_start..high_end].to_string(),
                call: (receiver_end, low_start),
                comma: (low_end, high_start),
                close: (high_end, end),
            };
            // The probe evaluates both bounds before dropping one, whereas `.min(hi)` /
            // `.max(lo)` skips the dropped bound. Route calls whose bounds could panic or
            // have side effects (calls, division, arithmetic overflow, indexing) to
            // source-built mutants so probes and builds never disagree.
            if is_infallible_bound(&node.args[0]) && is_infallible_bound(&node.args[1]) {
                self.push(kind, start, end, node.receiver.span());
            } else {
                let at = node.receiver.span().start();
                self.add_rebuild(Site {
                    id: NO_ID,
                    kind,
                    line: at.line,
                    column: at.column + 1,
                    start,
                    end,
                    text: self.source[start..end].to_string(),
                });
            }
        }
        if let Some(op) = rounding_op(&name)
            && node.args.is_empty()
            && node.turbofish.is_none()
            && node.attrs.is_empty()
            && let (Some((start, receiver_end)), Some(method), Some((_, end))) = (
                self.range(node.receiver.span()),
                self.range(node.method.span()),
                self.range(node.paren_token.span.close()),
            )
            && in_order(receiver_end, method.0)
            && in_order(method.1, end)
        {
            let kind = SiteKind::Rounding {
                op,
                receiver: self.source[start..receiver_end].to_string(),
                call: (receiver_end, end),
                method,
                non_negative: self.is_statically_non_negative(&node.receiver),
            };
            self.push(kind, start, end, node.receiver.span());
        }
        if (name == "all" || name == "any")
            && node.args.len() == 1
            && matches!(&node.args[0], syn::Expr::Closure(_))
            && node.turbofish.is_none()
            && node.attrs.is_empty()
            && let (
                Some((start, receiver_end)),
                Some(method),
                Some((pred_start, pred_end)),
                Some((_, end)),
            ) = (
                self.range(node.receiver.span()),
                self.range(node.method.span()),
                self.range(node.args[0].span()),
                self.range(node.paren_token.span.close()),
            )
            && in_order(receiver_end, method.0)
            && in_order(method.1, pred_start)
            && in_order(pred_end, end)
        {
            let kind = SiteKind::Quantifier {
                all: name == "all",
                receiver: self.source[start..receiver_end].to_string(),
                predicate: self.source[pred_start..pred_end].to_string(),
                call: (receiver_end, pred_start),
                close: (pred_end, end),
                method,
            };
            self.push(kind, start, end, node.receiver.span());
        }
        if (name == "position" || name == "rposition")
            && node.args.len() == 1
            && matches!(&node.args[0], syn::Expr::Closure(_))
            && node.turbofish.is_none()
            && node.attrs.is_empty()
            && let (
                Some((start, receiver_end)),
                Some(method),
                Some((pred_start, pred_end)),
                Some((_, end)),
            ) = (
                self.range(node.receiver.span()),
                self.range(node.method.span()),
                self.range(node.args[0].span()),
                self.range(node.paren_token.span.close()),
            )
            && in_order(receiver_end, method.0)
            && in_order(method.1, pred_start)
            && in_order(pred_end, end)
        {
            let kind = SiteKind::Position {
                forward: name == "position",
                receiver: self.source[start..receiver_end].to_string(),
                predicate: self.source[pred_start..pred_end].to_string(),
                call: (receiver_end, pred_start),
                close: (pred_end, end),
                method,
            };
            self.push(kind, start, end, node.receiver.span());
        }
        if let Some(op) = saturating_op(&name)
            && node.args.len() == 1
            && node.turbofish.is_none()
            && node.attrs.is_empty()
            && let (
                Some((start, receiver_end)),
                Some(method),
                Some((arg_start, arg_end)),
                Some((_, end)),
            ) = (
                self.range(node.receiver.span()),
                self.range(node.method.span()),
                self.range(node.args[0].span()),
                self.range(node.paren_token.span.close()),
            )
            && in_order(receiver_end, method.0)
            && in_order(method.1, arg_start)
            && in_order(arg_end, end)
        {
            let kind = SiteKind::SaturatingArith {
                op,
                receiver: self.source[start..receiver_end].to_string(),
                argument: self.source[arg_start..arg_end].to_string(),
                call: (receiver_end, arg_start),
                close: (arg_end, end),
                method,
            };
            self.push(kind, start, end, node.receiver.span());
        }
        if let Some(op) = trim_op(&name)
            && node.args.is_empty()
            && node.turbofish.is_none()
            && node.attrs.is_empty()
            && let (Some((start, receiver_end)), Some(method), Some((_, end))) = (
                self.range(node.receiver.span()),
                self.range(node.method.span()),
                self.range(node.paren_token.span.close()),
            )
            && in_order(receiver_end, method.0)
            && in_order(method.1, end)
        {
            let kind = SiteKind::StrTrim {
                op,
                receiver: self.source[start..receiver_end].to_string(),
                call: (receiver_end, end),
                method,
            };
            self.push(kind, start, end, node.receiver.span());
        }
        if name == "eq_ignore_ascii_case"
            && node.args.len() == 1
            && node.turbofish.is_none()
            && node.attrs.is_empty()
            && let (
                Some((start, receiver_end)),
                Some(method),
                Some((arg_start, arg_end)),
                Some((_, end)),
            ) = (
                self.range(node.receiver.span()),
                self.range(node.method.span()),
                self.range(node.args[0].span()),
                self.range(node.paren_token.span.close()),
            )
            && in_order(receiver_end, method.0)
            && in_order(method.1, arg_start)
            && in_order(arg_end, end)
        {
            let kind = SiteKind::StrCaseEq {
                receiver: self.source[start..receiver_end].to_string(),
                argument: self.source[arg_start..arg_end].to_string(),
                call: (receiver_end, arg_start),
                close: (arg_end, end),
                method,
            };
            self.push(kind, start, end, node.receiver.span());
        }
        if name == "abs"
            && node.args.is_empty()
            && node.turbofish.is_none()
            && node.attrs.is_empty()
            && let (Some((start, receiver_end)), Some(method), Some((_, end))) = (
                self.range(node.receiver.span()),
                self.range(node.method.span()),
                self.range(node.paren_token.span.close()),
            )
            && in_order(receiver_end, method.0)
            && in_order(method.1, end)
        {
            let kind = SiteKind::Abs {
                receiver: self.source[start..receiver_end].to_string(),
                call: (receiver_end, end),
                method,
            };
            self.push(kind, start, end, node.receiver.span());
        }
        if (name == "take" || name == "skip")
            && node.args.len() == 1
            && node.turbofish.is_none()
            && node.attrs.is_empty()
            && let (
                Some((start, receiver_end)),
                Some(method),
                Some((cnt_start, cnt_end)),
                Some((_, end)),
            ) = (
                self.range(node.receiver.span()),
                self.range(node.method.span()),
                self.range(node.args[0].span()),
                self.range(node.paren_token.span.close()),
            )
            && in_order(receiver_end, method.0)
            && in_order(method.1, cnt_start)
            && in_order(cnt_end, end)
        {
            let kind = SiteKind::IterLimit {
                take: name == "take",
                receiver: self.source[start..receiver_end].to_string(),
                count: self.source[cnt_start..cnt_end].to_string(),
                call: (receiver_end, cnt_start),
                close: (cnt_end, end),
                method,
            };
            self.push(kind, start, end, node.receiver.span());
        }
        if let Some(op) = endian_op(&name)
            && node.args.is_empty()
            && node.turbofish.is_none()
            && node.attrs.is_empty()
            && let (Some((start, receiver_end)), Some(method), Some((_, end))) = (
                self.range(node.receiver.span()),
                self.range(node.method.span()),
                self.range(node.paren_token.span.close()),
            )
            && in_order(receiver_end, method.0)
            && in_order(method.1, end)
        {
            let kind = SiteKind::EndianSwap {
                op,
                receiver: self.source[start..receiver_end].to_string(),
                call: (receiver_end, end),
                method,
            };
            self.push(kind, start, end, node.receiver.span());
        }
        if let Some(op) = bit_count_op(&name)
            && node.args.is_empty()
            && node.turbofish.is_none()
            && node.attrs.is_empty()
            && let (Some((start, receiver_end)), Some(method), Some((_, end))) = (
                self.range(node.receiver.span()),
                self.range(node.method.span()),
                self.range(node.paren_token.span.close()),
            )
            && in_order(receiver_end, method.0)
            && in_order(method.1, end)
        {
            let kind = SiteKind::BitCount {
                op,
                receiver: self.source[start..receiver_end].to_string(),
                call: (receiver_end, end),
                method,
            };
            self.push(kind, start, end, node.receiver.span());
        }
        if name == "contains"
            && node.args.len() == 1
            && node.turbofish.is_none()
            && node.attrs.is_empty()
            && let Some(array) = literal_array_receiver(&node.receiver)
            && (2..=8).contains(&array.elems.len())
            && let Some(keys) = array
                .elems
                .iter()
                .map(literal_key)
                .collect::<Option<Vec<_>>>()
            && let (Some((start, receiver_end)), Some((arg_start, arg_end)), Some((_, end))) = (
                self.range(node.receiver.span()),
                self.range(node.args[0].span()),
                self.range(node.paren_token.span.close()),
            )
            && in_order(receiver_end, arg_start)
            && in_order(arg_end, end)
        {
            let elem_spans: Option<Vec<(usize, usize)>> = array
                .elems
                .iter()
                .map(|elem| self.range(elem.span()))
                .collect();
            if let Some(spans) = elem_spans {
                let mut seen = HashSet::new();
                let all_unique = keys.iter().all(|(primary, secondary)| {
                    let ok_primary = seen.insert(primary.as_str());
                    let ok_secondary = secondary.as_deref().is_none_or(|k| seen.insert(k));
                    ok_primary && ok_secondary
                });
                if all_unique && spans.windows(2).all(|w| in_order(w[0].1, w[1].0)) {
                    let elements = spans
                        .iter()
                        .enumerate()
                        .map(|(i, &(es, ee))| {
                            let (rem_start, rem_end) = if i + 1 < spans.len() {
                                (es, spans[i + 1].0)
                            } else {
                                (spans[i - 1].1, ee)
                            };
                            (self.source[es..ee].to_string(), rem_start, rem_end)
                        })
                        .collect();
                    let kind = SiteKind::LiteralSet {
                        receiver: self.source[start..receiver_end].to_string(),
                        argument: self.source[arg_start..arg_end].to_string(),
                        call: (receiver_end, arg_start),
                        close: (arg_end, end),
                        elements,
                    };
                    // Probe only explicit shared-reference arguments (`&x`) so we never
                    // move a `&mut T` that would have been reborrowed or hide a `Deref`
                    // coercion behind `AnyLitSet`.
                    let probe = matches!(
                        strip_parens_ref(&node.args[0]),
                        syn::Expr::Reference(r) if r.mutability.is_none()
                    );
                    self.const_depth += (!probe) as usize;
                    self.push(kind, start, end, node.receiver.span());
                    self.const_depth -= (!probe) as usize;
                }
            }
        }
        if name == "contains"
            && !self.builds_only()
            && node.args.len() == 1
            && node.turbofish.is_none()
            && node.attrs.is_empty()
            && !matches!(
                strip_parens_ref(&node.args[0]),
                syn::Expr::Reference(r) if r.mutability.is_some()
            )
            && let syn::Expr::Range(range) = strip_parens_ref(&node.receiver)
            && range.attrs.is_empty()
            && let (Some(from), Some(to)) = (&range.start, &range.end)
            && let (
                Some((start, _)),
                Some((range_start, lhs_end)),
                Some((rhs_start, range_end)),
                Some((arg_start, arg_end)),
                Some((_, end)),
            ) = (
                self.range(node.receiver.span()),
                self.range(from.span()),
                self.range(to.span()),
                self.range(node.args[0].span()),
                self.range(node.paren_token.span.close()),
            )
            && !self.indexed_ranges.contains(&range_start)
            && in_order(start, range_start)
            && in_order(lhs_end, rhs_start)
            && in_order(range_end, arg_start)
            && in_order(arg_end, end)
        {
            self.indexed_ranges.insert(range_start);
            let kind = SiteKind::RangeContains {
                inclusive: matches!(range.limits, syn::RangeLimits::Closed(_)),
                lhs: self.source[range_start..lhs_end].to_string(),
                rhs: self.source[rhs_start..range_end].to_string(),
                argument: self.source[arg_start..arg_end].to_string(),
                open: (start, range_start),
                gap: (lhs_end, rhs_start),
                call: (range_end, arg_start),
                close: (arg_end, end),
            };
            self.push(kind, start, end, node.receiver.span());
        }
        if (name == "get" || name == "get_mut")
            && !self.builds_only()
            && node.args.len() == 1
            && node.turbofish.is_none()
            && node.attrs.is_empty()
            && is_simple_place(&node.receiver)
            && let syn::Expr::Range(range) = strip_parens_ref(&node.args[0])
            && range.attrs.is_empty()
            && let (Some(from), Some(to)) = (&range.start, &range.end)
            && self.safe_range_bound(&node.receiver, from)
            && self.safe_range_bound(&node.receiver, to)
            && let (
                Some((base_start, base_end)),
                Some((range_start, lhs_end)),
                Some((rhs_start, range_end)),
                Some((_, outer_end)),
            ) = (
                self.range(node.receiver.span()),
                self.range(from.span()),
                self.range(to.span()),
                self.range(node.paren_token.span.close()),
            )
            && !self.indexed_ranges.contains(&range_start)
            && !self.source[base_start..base_end].contains('\n')
            && in_order(base_end, range_start)
            && in_order(lhs_end, rhs_start)
            && in_order(range_end, outer_end)
        {
            self.indexed_ranges.insert(range_start);
            let at = node.receiver.span().start();
            let mode = if name == "get_mut" {
                RangeIndexMode::GetMut
            } else {
                RangeIndexMode::Get
            };
            let kind = SiteKind::Range {
                inclusive: matches!(range.limits, syn::RangeLimits::Closed(_)),
                lhs: self.source[range_start..lhs_end].to_string(),
                rhs: self.source[rhs_start..range_end].to_string(),
                gap: (lhs_end, rhs_start),
                index: Some(RangeIndex {
                    mode,
                    base: self.source[base_start..base_end].to_string(),
                    head: (base_start, range_start),
                    close_bracket: (range_end, outer_end),
                }),
            };
            self.add(Site {
                id: 0,
                kind,
                line: at.line,
                column: at.column + 1,
                start: base_start,
                end: outer_end,
                text: self.source[range_start..range_end].to_string(),
            });
        }
        if is_read_only_slice_method(&name)
            && node.attrs.is_empty()
            && let syn::Expr::Index(idx) = &*node.receiver
            && let Some((idx_start, _)) = self.range(idx.span())
        {
            self.try_record_indexed_range(RangeIndexMode::Deref, idx_start, idx.span(), idx);
        }
        visit::visit_expr_method_call(self, node);
    }

    fn visit_expr_reference(&mut self, node: &'ast syn::ExprReference) {
        if node.attrs.is_empty()
            && let syn::Expr::Index(idx) = &*node.expr
            && let Some((ref_start, _)) = self.range(node.span())
        {
            let mode = if node.mutability.is_some() {
                RangeIndexMode::RefMut
            } else {
                RangeIndexMode::Ref
            };
            self.try_record_indexed_range(mode, ref_start, node.span(), idx);
        }
        visit::visit_expr_reference(self, node);
    }

    fn visit_expr_for_loop(&mut self, node: &'ast syn::ExprForLoop) {
        let mut over = &*node.expr;
        while let syn::Expr::Paren(syn::ExprParen { expr, .. })
        | syn::Expr::Group(syn::ExprGroup { expr, .. }) = over
        {
            over = expr;
        }
        if let syn::Expr::Range(syn::ExprRange {
            start: Some(from), ..
        }) = over
            && let Some((start, _)) = self.range(from.span())
        {
            self.for_ranges.insert(start);
        }
        for attr in &node.attrs {
            self.visit_attribute(attr);
        }
        if let Some(label) = &node.label {
            self.visit_label(label);
        }
        self.visit_expr(&node.expr);
        self.push_type_scope();
        let elem_ty = self
            .infer_init_local_type(&node.expr)
            .and_then(|ty| match ty {
                LocalBitType::SliceOf(elem) => Some(LocalBitType::Value(elem)),
                LocalBitType::Value(_) => None,
            });
        match (&*node.pat, elem_ty) {
            (syn::Pat::Ident(ident), Some(ty)) => {
                self.bind_type(ident.ident.to_string(), Some(ty));
                if let Some((_, subpat)) = &ident.subpat {
                    self.bind_pat_unknown(subpat);
                }
            }
            (syn::Pat::Reference(reference), Some(ty)) => {
                if let syn::Pat::Ident(ident) = &*reference.pat {
                    self.bind_type(ident.ident.to_string(), Some(ty));
                    if let Some((_, subpat)) = &ident.subpat {
                        self.bind_pat_unknown(subpat);
                    }
                } else {
                    self.bind_pat_unknown(&node.pat);
                }
            }
            _ => self.bind_pat_unknown(&node.pat),
        }
        self.visit_pat(&node.pat);
        let prev_in_loop = self.in_loop;
        let prev_unit_break = self.loop_allows_unit_break;
        self.in_loop = true;
        self.loop_allows_unit_break = true;
        self.visit_block(&node.body);
        self.in_loop = prev_in_loop;
        self.loop_allows_unit_break = prev_unit_break;
        self.pop_type_scope();
    }

    fn visit_expr_let(&mut self, node: &'ast syn::ExprLet) {
        for attr in &node.attrs {
            self.visit_attribute(attr);
        }
        self.visit_expr(&node.expr);
        self.bind_pat_unknown(&node.pat);
        self.visit_pat(&node.pat);
    }

    fn visit_expr_if(&mut self, node: &'ast syn::ExprIf) {
        for attr in &node.attrs {
            self.visit_attribute(attr);
        }
        self.push_type_scope();
        self.visit_expr(&node.cond);
        if let Some(pair) = self.pure_ne_guard(&node.cond, &node.then_branch) {
            self.ne_guards.push(pair);
            self.visit_block(&node.then_branch);
            self.ne_guards.pop();
        } else {
            self.visit_block(&node.then_branch);
        }
        self.pop_type_scope();
        if let Some((_, else_branch)) = &node.else_branch {
            self.visit_expr(else_branch);
        }
    }

    fn visit_expr_while(&mut self, node: &'ast syn::ExprWhile) {
        for attr in &node.attrs {
            self.visit_attribute(attr);
        }
        if let Some(label) = &node.label {
            self.visit_label(label);
        }
        self.push_type_scope();
        self.visit_expr(&node.cond);
        let prev_in_loop = self.in_loop;
        let prev_unit_break = self.loop_allows_unit_break;
        self.in_loop = true;
        self.loop_allows_unit_break = true;
        self.visit_block(&node.body);
        self.in_loop = prev_in_loop;
        self.loop_allows_unit_break = prev_unit_break;
        self.pop_type_scope();
    }

    fn visit_expr_loop(&mut self, node: &'ast syn::ExprLoop) {
        for attr in &node.attrs {
            self.visit_attribute(attr);
        }
        if let Some(label) = &node.label {
            self.visit_label(label);
        }
        let prev_in_loop = self.in_loop;
        let prev_unit_break = self.loop_allows_unit_break;
        self.in_loop = true;
        // `loop` may return a non-unit value via `break expr;` or diverge (`!`), so
        // mutating `continue` into a value-less `break;` could fail to type-check.
        self.loop_allows_unit_break = false;
        self.visit_block(&node.body);
        self.in_loop = prev_in_loop;
        self.loop_allows_unit_break = prev_unit_break;
    }

    fn visit_expr_break(&mut self, node: &'ast syn::ExprBreak) {
        if self.in_loop
            && node.label.is_none()
            && node.expr.is_none()
            && node.attrs.is_empty()
            && let Some((start, end)) = self.range(node.span())
        {
            self.push(
                SiteKind::LoopCtrl { is_break: true },
                start,
                end,
                node.span(),
            );
        }
        visit::visit_expr_break(self, node);
    }

    fn visit_expr_continue(&mut self, node: &'ast syn::ExprContinue) {
        if self.in_loop
            && self.loop_allows_unit_break
            && node.label.is_none()
            && node.attrs.is_empty()
            && let Some((start, end)) = self.range(node.span())
        {
            self.push(
                SiteKind::LoopCtrl { is_break: false },
                start,
                end,
                node.span(),
            );
        }
        visit::visit_expr_continue(self, node);
    }

    fn visit_expr_range(&mut self, node: &'ast syn::ExprRange) {
        // With two literals nothing fixes the integer type before the probe is resolved,
        // and it would be taken for `i32` (`for i in 0..16 { words[i] }`).
        if let (Some(from), Some(to)) = (&node.start, &node.end)
            && node.attrs.is_empty()
            && let (Some((start, lhs_end)), Some((rhs_start, end))) =
                (self.range(from.span()), self.range(to.span()))
            && in_order(lhs_end, rhs_start)
            && !self.indexed_ranges.contains(&start)
        {
            let kind = SiteKind::Range {
                inclusive: matches!(node.limits, syn::RangeLimits::Closed(_)),
                lhs: self.source[start..lhs_end].to_string(),
                rhs: self.source[rhs_start..end].to_string(),
                gap: (lhs_end, rhs_start),
                index: None,
            };
            // `a..b + 1` in place of `a..=b` gives a `for` the same numbers, and that is
            // all a `for` takes from its range. Anywhere else the two are told apart (by
            // their type, by `end_bound`, by a field): there the mutant is the range as it
            // is written in the source, and it is built like the code of a `const fn`.
            // So is a range of two literals, wherever it is: nothing fixes their type
            // before a probe is resolved, and it would be taken for `i32`.
            let built = !self.for_ranges.contains(&start) || (is_literal(from) && is_literal(to));
            self.const_depth += built as usize;
            self.push(kind, start, end, from.span());
            self.const_depth -= built as usize;
        }
        visit::visit_expr_range(self, node);
    }

    fn visit_expr_match(&mut self, node: &'ast syn::ExprMatch) {
        // A binding or `_` takes everything: with such a last arm the match stays
        // exhaustive when an arm above it stops matching.
        let catches_all = |arm: &syn::Arm| {
            arm.guard.is_none()
                && match &arm.pat {
                    syn::Pat::Wild(_) => true,
                    syn::Pat::Ident(p) => {
                        p.subpat.is_none()
                            && p.ident
                                .to_string()
                                .starts_with(|c: char| c.is_lowercase() || c == '_')
                    }
                    _ => false,
                }
        };
        let mut removable = vec![];
        let has_wildcard = node
            .arms
            .iter()
            .any(|arm| matches!(arm.pat, syn::Pat::Wild(_)));
        let final_catches_all = node.arms.last().is_some_and(catches_all);
        for arm in &node.arms {
            if is_test_only(&arm.attrs) || is_skipped(&arm.attrs) {
                continue;
            }
            // The last arm is not probed: where it takes everything, it is a catch-all.
            let probe = final_catches_all && arm.attrs.is_empty() && !catches_all(arm);
            let literal =
                has_wildcard && !matches!(arm.pat, syn::Pat::Wild(_)) && arm.guard.is_none();
            if !probe && !literal {
                continue;
            }
            let (Some((start, pat_end)), Some((remove_start, remove_end)), Some((arrow, _))) = (
                self.range(arm.pat.span()),
                self.range(arm.span()),
                self.range(arm.fat_arrow_token.span()),
            ) else {
                continue;
            };
            let guard = match &arm.guard {
                None => ArmGuard::None(arrow),
                // The arm with `false` for its guard is the program as it is.
                Some((_, expr)) if written_bool(expr) == Some(false) => continue,
                Some((_, expr)) => match self.range(expr.span()) {
                    Some((from, to)) => ArmGuard::Existing(from, to),
                    None => continue,
                },
            };
            let pattern = match guard {
                ArmGuard::Existing(from, to) => format!(
                    "{} if {}",
                    &self.source[start..pat_end],
                    &self.source[from..to]
                ),
                ArmGuard::None(_) => self.source[start..pat_end].to_string(),
            };
            let end = arm
                .comma
                .as_ref()
                .and_then(|comma| self.range(comma.span()))
                .map_or(remove_end, |(_, end)| end);
            let at = arm.pat.span().start();
            removable.push(start);
            let site = Site {
                id: 0,
                kind: SiteKind::Arm {
                    pattern: pattern.clone(),
                    guard,
                    removal: (remove_start, end),
                },
                line: at.line,
                column: at.column + 1,
                start,
                end,
                text: format!("{pattern} => .."),
            };
            if probe {
                self.add(site);
            } else {
                self.add_rebuild(site);
            }
        }
        // Any guard can be `true` or `false` instead: a guarded arm never counts for
        // the match being exhaustive. A `let` in a guard binds names for the arm.
        for arm in node.arms.iter().filter(|arm| arm.attrs.is_empty()) {
            if let Some((_, guard)) = &arm.guard
                && !matches!(**guard, syn::Expr::Let(_))
                && !in_let_chain(guard)
                && let (Some((start, end)), Some((pattern, _))) =
                    (self.range(guard.span()), self.range(arm.pat.span()))
            {
                let can_be_false = !removable.contains(&pattern);
                let kind = SiteKind::Guard { can_be_false };
                if written_bool(guard) == Some(true) && !can_be_false {
                    // Written `true`, and `false` is the arm removed: no mutant is left.
                } else if written_bool(guard).is_some() {
                    // A guard written `true` or `false` is one of its two mutants: the
                    // other is built, as a probe would report the one that is the
                    // program for never being told from it.
                    let at = guard.span().start();
                    self.add_rebuild(Site {
                        id: 0,
                        kind,
                        line: at.line,
                        column: at.column + 1,
                        start,
                        end,
                        text: self.source[start..end].to_string(),
                    });
                } else {
                    self.push(kind, start, end, guard.span());
                }
            }
        }
        visit::visit_expr_match(self, node);
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        if !is_test_only(&arm.attrs) && !is_skipped(&arm.attrs) {
            self.note_whole_assignment(&arm.body);
            self.push_type_scope();
            self.bind_pat_unknown(&arm.pat);
            visit::visit_arm(self, arm);
            self.pop_type_scope();
        }
    }

    fn visit_field_value(&mut self, field: &'ast syn::FieldValue) {
        if !is_test_only(&field.attrs) && !is_skipped(&field.attrs) {
            visit::visit_field_value(self, field);
        }
    }

    fn visit_expr_struct(&mut self, node: &'ast syn::ExprStruct) {
        if is_test_only(&node.attrs) || is_skipped(&node.attrs) {
            return;
        }
        // Only probes read the base again. Source mutants delete a field in place.
        let from_base = node.rest.as_deref().and_then(|base| {
            if !node.attrs.is_empty() || node.qself.is_some() {
                return None;
            }
            let (from, to) = self.range(base.span())?;
            let written = &self.source[from..to];
            match base {
                base if is_plain_place(base) => Some(format!("({written})")),
                syn::Expr::Call(call)
                    if call.attrs.is_empty()
                        && call.args.is_empty()
                        && matches!(*call.func, syn::Expr::Path(_)) =>
                {
                    let (from, to) = self.range(node.path.span())?;
                    Some(format!("({} {{ ..{written} }})", &self.source[from..to]))
                }
                _ => None,
            }
        });
        if node.rest.is_some() {
            for pair in node.fields.pairs() {
                let field = pair.value();
                if is_test_only(&field.attrs) || is_skipped(&field.attrs) {
                    continue;
                }
                let name = match &field.member {
                    syn::Member::Named(name) => name.to_string(),
                    syn::Member::Unnamed(index) => index.index.to_string(),
                };
                let (Some((start, _)), Some((value, end)), Some((remove_start, _))) = (
                    self.range(field.member.span()),
                    self.range(field.expr.span()),
                    self.range(field.span()),
                ) else {
                    continue;
                };
                let remove_end = pair
                    .punct()
                    .and_then(|comma| self.range(comma.span()))
                    .map_or(end, |(_, end)| end);
                let from_base = from_base
                    .as_ref()
                    .filter(|_| field.attrs.is_empty())
                    .map(|base| format!("{base}.{name}"));
                let probe = from_base.is_some();
                let kind = SiteKind::Field {
                    from_base,
                    name,
                    shorthand: field.colon_token.is_none(),
                    removal: (remove_start, remove_end),
                };
                let at = field.member.span().start();
                let site = Site {
                    id: 0,
                    kind,
                    line: at.line,
                    column: at.column + 1,
                    start: if probe { value } else { remove_start },
                    end,
                    text: self.source[start..end].to_string(),
                };
                if probe {
                    self.add(site);
                } else {
                    self.add_rebuild(site);
                }
            }
        }
        visit::visit_expr_struct(self, node);
    }

    fn visit_expr_unary(&mut self, node: &'ast syn::ExprUnary) {
        let joins = |start: usize, operand_start: usize| {
            let prev = self.source[..start].chars().next_back();
            let next = self.source[operand_start..].chars().next();
            // Any two adjacent non-delimiter characters can glue into a different token or
            // comment (`return!x` -> `returnx`, `return!℘` -> `return℘`, `a/!*b` -> `a/*b`).
            let glues = |c: char| {
                !c.is_whitespace() && !matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';')
            };
            prev.is_some_and(glues) && next.is_some_and(glues)
        };
        if let syn::UnOp::Not(bang) = &node.op
            && node.attrs.is_empty()
            && let (Some((start, _)), Some((operand_start, end))) =
                (self.range(bang.span()), self.range(node.expr.span()))
            && in_order(start, operand_start)
        {
            let kind = SiteKind::Not {
                bang: (start, operand_start),
                operand: self.source[operand_start..end].to_string(),
                needs_space: joins(start, operand_start),
            };
            self.push(kind, start, end, bang.span());
        }
        if let syn::UnOp::Neg(minus) = &node.op
            && node.attrs.is_empty()
            && let (Some((start, _)), Some((operand_start, end))) =
                (self.range(minus.span()), self.range(node.expr.span()))
            && in_order(start, operand_start)
        {
            let zero = match &*node.expr {
                syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Int(lit),
                    ..
                }) => lit.base10_parse::<u128>().is_ok_and(|v| v == 0),
                // Not a float: `-0.0` is not `0.0` (`1.0 / -0.0` is minus infinity).
                _ => false,
            };
            if !zero {
                let kind = SiteKind::Neg {
                    minus: (start, operand_start),
                    operand: self.source[operand_start..end].to_string(),
                    literal: matches!(*node.expr, syn::Expr::Lit(_)),
                    needs_space: joins(start, operand_start),
                };
                self.push(kind, start, end, minus.span());
            }
        }
        visit::visit_expr_unary(self, node);
    }

    fn visit_expr_binary(&mut self, node: &'ast syn::ExprBinary) {
        if let Some(op) = cmp_op(&node.op)
            && node.attrs.is_empty()
            && let (Some((start, lhs_end)), Some((rhs_start, end))) =
                (self.range(node.left.span()), self.range(node.right.span()))
            && in_order(lhs_end, rhs_start)
        {
            let literal = match (int_literal(&node.left), int_literal(&node.right)) {
                (None, Some(k)) => LiteralSide::Rhs(k),
                (Some(k), None) => LiteralSide::Lhs(k),
                _ => LiteralSide::None,
            };
            let lhs_text = self.source[start..lhs_end].to_string();
            let rhs_text = self.source[rhs_start..end].to_string();
            let under_guard = matches!(op, CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge)
                && is_pure_guard_operand(&node.left)
                && is_pure_guard_operand(&node.right)
                && self.is_guarded_ne(&lhs_text, &rhs_text);
            let fixed = if self
                .names
                .compares_sizes(&node.left, &node.right, &self.context)
            {
                Some(Fixed::Sizes)
            } else {
                self.context.is_generic().then_some(Fixed::OpenTypes)
            };
            if let Some(fixed) = fixed {
                self.found.fixed.insert((start, end), fixed);
            }
            let guarded_ne = under_guard && self.compares_primitives(&node.left, &node.right);
            let kind = SiteKind::Cmp {
                op,
                lhs: lhs_text,
                rhs: rhs_text,
                literal,
                gap: (lhs_end, rhs_start),
                guarded_ne,
                guarded_ne_if_primitive: under_guard
                    && !guarded_ne
                    && !calls_negation(&node.left)
                    && !calls_negation(&node.right),
            };
            self.push(kind, start, end, node.left.span());
        } else if node.attrs.is_empty()
            && let (Some((start, lhs_end)), Some((rhs_start, end))) =
                (self.range(node.left.span()), self.range(node.right.span()))
            && in_order(lhs_end, rhs_start)
        {
            let lhs = self.source[start..lhs_end].to_string();
            let rhs = self.source[rhs_start..end].to_string();
            let gap = (lhs_end, rhs_start);
            let logic = match &node.op {
                syn::BinOp::And(_) => Some(true),
                syn::BinOp::Or(_) => Some(false),
                _ => None,
            };
            if let Some(and) = logic {
                if !in_let_chain(&node.left) && !matches!(*node.right, syn::Expr::Let(_)) {
                    self.push(
                        SiteKind::Logic { and, lhs, rhs, gap },
                        start,
                        end,
                        node.op.span(),
                    );
                }
            } else if let Some((op, assign)) = arith_op(&node.op) {
                // Two literals have no type until the context gives them one, and a
                // probe is a context of its own.
                let literals = is_literal(&node.left) && is_literal(&node.right);
                let is_disjoint_candidate =
                    !assign && matches!(op, ArithOp::BitOr | ArithOp::BitXor);
                if is_disjoint_candidate
                    && (self.names).both_fixed(&node.left, &node.right, &self.context)
                {
                    self.found.fixed.insert((start, end), Fixed::Bits);
                }
                let (local_types, shadowed_prims) = if is_disjoint_candidate {
                    (
                        self.referenced_local_types(&node.left, &node.right),
                        self.shadowed_prims.clone(),
                    )
                } else {
                    (Vec::new(), Vec::new())
                };
                let cast_probes = if is_disjoint_candidate && !literals && !self.builds_only() {
                    self.collect_cast_probes(&node.left, &node.right)
                } else {
                    Vec::new()
                };
                let kind = SiteKind::Arith {
                    op,
                    assign,
                    lhs,
                    rhs,
                    gap,
                    local_types,
                    shadowed_prims,
                    cast_probes,
                };
                // The probe of `place op= value` evaluates the value first (see `render`).
                // That cannot be seen when the place is plain, the value does not move
                // the reference the place goes through, and the temporaries of the value
                // are dropped where they were.
                let probed_assignment = is_plain_place(&node.left)
                    && self.whole_assignments.contains(&start)
                    && !writes_root(&node.right, &node.left);
                if !literals && (!assign || probed_assignment) {
                    self.push(kind, start, end, node.left.span());
                } else {
                    // Which of the place and the value is evaluated first depends on
                    // the type, which a probe would have to know.
                    let at = node.left.span().start();
                    self.found.rebuild_sites.push(Site {
                        id: NO_ID,
                        kind,
                        line: at.line,
                        column: at.column + 1,
                        start,
                        end,
                        text: self.source[start..end].to_string(),
                    });
                }
            }
        }
        visit::visit_expr_binary(self, node);
    }
}

fn rounding_op(name: &str) -> Option<RoundingOp> {
    match name {
        "floor" => Some(RoundingOp::Floor),
        "ceil" => Some(RoundingOp::Ceil),
        "round" => Some(RoundingOp::Round),
        "trunc" => Some(RoundingOp::Trunc),
        _ => None,
    }
}

fn saturating_op(name: &str) -> Option<SaturatingOp> {
    match name {
        "saturating_add" => Some(SaturatingOp::SatAdd),
        "saturating_sub" => Some(SaturatingOp::SatSub),
        "saturating_mul" => Some(SaturatingOp::SatMul),
        "wrapping_add" => Some(SaturatingOp::WrapAdd),
        "wrapping_sub" => Some(SaturatingOp::WrapSub),
        "wrapping_mul" => Some(SaturatingOp::WrapMul),
        _ => None,
    }
}

fn trim_op(name: &str) -> Option<TrimOp> {
    match name {
        "trim" => Some(TrimOp::Trim),
        "trim_start" => Some(TrimOp::TrimStart),
        "trim_end" => Some(TrimOp::TrimEnd),
        _ => None,
    }
}

fn endian_op(name: &str) -> Option<EndianOp> {
    match name {
        "to_be_bytes" => Some(EndianOp::ToBeBytes),
        "to_le_bytes" => Some(EndianOp::ToLeBytes),
        "to_be" => Some(EndianOp::ToBe),
        "to_le" => Some(EndianOp::ToLe),
        _ => None,
    }
}

fn bit_count_op(name: &str) -> Option<BitCountOp> {
    match name {
        "leading_zeros" => Some(BitCountOp::LeadingZeros),
        "trailing_zeros" => Some(BitCountOp::TrailingZeros),
        "leading_ones" => Some(BitCountOp::LeadingOnes),
        "trailing_ones" => Some(BitCountOp::TrailingOnes),
        _ => None,
    }
}

fn is_int_one(mut expr: &syn::Expr) -> bool {
    while let syn::Expr::Paren(syn::ExprParen { expr: inner, .. })
    | syn::Expr::Group(syn::ExprGroup { expr: inner, .. }) = expr
    {
        expr = inner;
    }
    matches!(
        expr,
        syn::Expr::Lit(syn::ExprLit {
            attrs,
            lit: syn::Lit::Int(n),
        }) if attrs.is_empty() && n.base10_parse::<usize>().ok() == Some(1)
    )
}

fn literal_array_receiver(mut expr: &syn::Expr) -> Option<&syn::ExprArray> {
    loop {
        match expr {
            syn::Expr::Paren(syn::ExprParen { expr: inner, .. })
            | syn::Expr::Group(syn::ExprGroup { expr: inner, .. }) => expr = inner,
            syn::Expr::Reference(syn::ExprReference {
                mutability: None,
                expr: inner,
                ..
            }) => expr = inner,
            syn::Expr::Array(array) if array.attrs.is_empty() => return Some(array),
            _ => return None,
        }
    }
}

/// A clamp bound that cannot have side effects or panic (literals, negated literals, and
/// plain paths/fields/derefs/references).
///
/// Soundness: the clamp probe names each bound more than once, so a bound must give the
/// same value each time and do nothing else; no index (it can panic) and no call.
fn is_infallible_bound(expr: &syn::Expr) -> bool {
    if has_conditional_or_skip_attr(expr) {
        return false;
    }
    match expr {
        syn::Expr::Paren(e) => is_infallible_bound(&e.expr),
        syn::Expr::Group(e) => is_infallible_bound(&e.expr),
        syn::Expr::Cast(e) if e.attrs.is_empty() => is_infallible_cast_source(&e.expr),
        syn::Expr::Lit(e) => e.attrs.is_empty(),
        syn::Expr::Unary(syn::ExprUnary {
            attrs,
            op: syn::UnOp::Neg(_),
            expr,
        }) if attrs.is_empty() => matches!(expr.as_ref(), syn::Expr::Lit(_)),
        syn::Expr::Reference(syn::ExprReference {
            attrs,
            mutability: None,
            expr,
            ..
        }) if attrs.is_empty() => is_infallible_bound(expr),
        other => is_plain_place(other),
    }
}

/// A cast source that cannot trigger user-defined `Deref` or any side effect.
fn is_infallible_cast_source(expr: &syn::Expr) -> bool {
    if has_conditional_or_skip_attr(expr) {
        return false;
    }
    match expr {
        syn::Expr::Paren(e) => is_infallible_cast_source(&e.expr),
        syn::Expr::Group(e) => is_infallible_cast_source(&e.expr),
        syn::Expr::Lit(e) => e.attrs.is_empty(),
        syn::Expr::Path(e) => e.attrs.is_empty(),
        syn::Expr::Cast(e) => e.attrs.is_empty() && is_infallible_cast_source(&e.expr),
        syn::Expr::Unary(syn::ExprUnary {
            attrs,
            op: syn::UnOp::Neg(_),
            expr,
        }) if attrs.is_empty() => matches!(expr.as_ref(), syn::Expr::Lit(_)),
        _ => false,
    }
}

/// Canonical value key(s) for a primitive literal element in `[lit1, lit2, ...].contains(&x)`.
/// For unsuffixed floats, returns both `f64` and `f32` keys so values that round to the same
/// `f32` (when inferred as `f32`) are treated as duplicates rather than equivalent mutants.
fn literal_key(mut expr: &syn::Expr) -> Option<(String, Option<String>)> {
    while let syn::Expr::Paren(syn::ExprParen {
        attrs, expr: inner, ..
    })
    | syn::Expr::Group(syn::ExprGroup {
        attrs, expr: inner, ..
    }) = expr
    {
        if !attrs.is_empty() {
            return None;
        }
        expr = inner;
    }
    let float_keys = |f: &syn::LitFloat, neg: bool| -> Option<(String, Option<String>)> {
        let sign = if neg { -1.0 } else { 1.0 };
        match f.suffix() {
            "f32" => {
                let v = f.base10_parse::<f32>().ok()? * sign as f32;
                let bits = if v == 0.0 {
                    0.0f32.to_bits()
                } else {
                    v.to_bits()
                };
                Some((format!("f32:{bits:08x}"), None))
            }
            "f64" => {
                let v = f.base10_parse::<f64>().ok()? * sign;
                let bits = if v == 0.0 {
                    0.0f64.to_bits()
                } else {
                    v.to_bits()
                };
                Some((format!("f64:{bits:016x}"), None))
            }
            "" => {
                let v64 = f.base10_parse::<f64>().ok()? * sign;
                let bits64 = if v64 == 0.0 {
                    0.0f64.to_bits()
                } else {
                    v64.to_bits()
                };
                let v32 = f.base10_parse::<f32>().ok()? * sign as f32;
                let bits32 = if v32 == 0.0 {
                    0.0f32.to_bits()
                } else {
                    v32.to_bits()
                };
                Some((
                    format!("f64:{bits64:016x}"),
                    Some(format!("f32:{bits32:08x}")),
                ))
            }
            _ => None,
        }
    };
    match expr {
        syn::Expr::Lit(syn::ExprLit { attrs, lit }) if attrs.is_empty() => match lit {
            syn::Lit::Int(n) => {
                if let Ok(v) = n.base10_parse::<i128>() {
                    Some((format!("int:{v}"), None))
                } else {
                    n.base10_parse::<u128>()
                        .ok()
                        .map(|v| (format!("uint:{v}"), None))
                }
            }
            syn::Lit::Float(f) => float_keys(f, false),
            syn::Lit::Str(s) => Some((format!("str:{}", s.value()), None)),
            syn::Lit::ByteStr(b) => Some((format!("bstr:{:?}", b.value()), None)),
            syn::Lit::CStr(c) => Some((format!("cstr:{:?}", c.value()), None)),
            syn::Lit::Char(c) => Some((format!("char:{}", c.value()), None)),
            syn::Lit::Byte(b) => Some((format!("int:{}", b.value()), None)),
            syn::Lit::Bool(b) => Some((format!("bool:{}", b.value()), None)),
            _ => None,
        },
        syn::Expr::Unary(syn::ExprUnary {
            attrs,
            op: syn::UnOp::Neg(_),
            expr,
        }) if attrs.is_empty() => match expr.as_ref() {
            syn::Expr::Lit(syn::ExprLit {
                attrs,
                lit: syn::Lit::Int(n),
            }) if attrs.is_empty() => n
                .base10_parse::<i128>()
                .ok()
                .and_then(i128::checked_neg)
                .map(|v| (format!("int:{v}"), None)),
            syn::Expr::Lit(syn::ExprLit {
                attrs,
                lit: syn::Lit::Float(f),
            }) if attrs.is_empty() => float_keys(f, true),
            _ => None,
        },
        _ => None,
    }
}

fn strip_parens_ref(mut expr: &syn::Expr) -> &syn::Expr {
    while let syn::Expr::Paren(syn::ExprParen {
        attrs, expr: inner, ..
    })
    | syn::Expr::Group(syn::ExprGroup {
        attrs, expr: inner, ..
    }) = expr
    {
        if !attrs.is_empty() {
            break;
        }
        expr = inner;
    }
    expr
}

/// The names under which this file knows the global allocator: the names of the trait
/// `GlobalAlloc` (its own, and those it is imported as), and the types of the statics
/// that are marked `#[global_allocator]`.
#[derive(Default)]
struct Allocators {
    traits: BTreeSet<String>,
    types: BTreeSet<String>,
}

impl Allocators {
    fn of(file: &syn::File) -> Allocators {
        struct Collect(Allocators);
        impl Collect {
            fn use_tree(&mut self, tree: &syn::UseTree) {
                match tree {
                    syn::UseTree::Path(p) => self.use_tree(&p.tree),
                    syn::UseTree::Rename(r) if r.ident.unraw() == "GlobalAlloc" => {
                        self.0.traits.insert(r.rename.unraw().to_string());
                    }
                    syn::UseTree::Group(g) => {
                        for item in &g.items {
                            self.use_tree(item);
                        }
                    }
                    _ => {}
                }
            }
        }
        impl<'ast> Visit<'ast> for Collect {
            fn visit_item_use(&mut self, node: &'ast syn::ItemUse) {
                self.use_tree(&node.tree);
            }
            fn visit_item_static(&mut self, node: &'ast syn::ItemStatic) {
                if node
                    .attrs
                    .iter()
                    .any(|a| a.path().is_ident("global_allocator"))
                    && let Some(name) = type_name(&node.ty)
                {
                    self.0.types.insert(name);
                }
                visit::visit_item_static(self, node);
            }
        }
        let mut found = Collect(Allocators::default());
        found.0.traits.insert("GlobalAlloc".to_string());
        found.visit_file(file);
        found.0
    }

    /// `unsafe impl GlobalAlloc for T`, by whatever path or name the trait is named, and
    /// any `unsafe impl` of a trait for the type of the `#[global_allocator]`: only an
    /// `unsafe impl` can be the allocator.
    /// Whether the file has the `impl` of a global allocator, or its static, anywhere.
    fn any_in(&self, file: &syn::File) -> bool {
        struct Finds<'a>(&'a Allocators, bool);
        impl<'ast> Visit<'ast> for Finds<'_> {
            fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
                self.1 |= self.0.is_allocator_impl(node);
                visit::visit_item_impl(self, node);
            }
            fn visit_item_static(&mut self, node: &'ast syn::ItemStatic) {
                self.1 |= node
                    .attrs
                    .iter()
                    .any(|attr| attr.path().is_ident("global_allocator"));
                visit::visit_item_static(self, node);
            }
        }
        let mut finds = Finds(self, false);
        finds.visit_file(file);
        finds.1
    }

    fn is_allocator_impl(&self, node: &syn::ItemImpl) -> bool {
        let Some((None, path, _)) = &node.trait_ else {
            return false;
        };
        node.unsafety.is_some()
            && (path
                .segments
                .last()
                .is_some_and(|last| self.traits.contains(&last.ident.unraw().to_string()))
                || type_name(&node.self_ty).is_some_and(|name| self.types.contains(&name)))
    }
}

/// The last name of a type's path (`Counting` of `heap::Counting<System>`).
fn type_name(ty: &syn::Type) -> Option<String> {
    match strip_type_wrappers(ty) {
        syn::Type::Path(p) if p.qself.is_none() => p
            .path
            .segments
            .last()
            .map(|last| last.ident.unraw().to_string()),
        _ => None,
    }
}

/// An operand of `if a != b { return .. }` made of paths, fields, literals, shared
/// references and negations: no call, no index, no dereference.
///
/// Soundness: a comparison of the same operands under the guard is taken to never see
/// them equal (`guarded_ne`), which leaves out mutants. That is only true if the operands
/// cannot change or give another value in between: what a user's `Deref` or `Index`
/// returns could, so neither is allowed here. (`a.x` may go through a `Deref` that the
/// source does not show. One that returns another place each time is not provided for.)
fn is_pure_guard_operand(expr: &syn::Expr) -> bool {
    match strip_parens_ref(expr) {
        syn::Expr::Path(p) => p.qself.is_none() && p.attrs.is_empty(),
        syn::Expr::Field(f) => f.attrs.is_empty() && is_pure_guard_operand(&f.base),
        syn::Expr::Lit(l) => l.attrs.is_empty(),
        syn::Expr::Reference(r) => {
            r.attrs.is_empty() && r.mutability.is_none() && is_pure_guard_operand(&r.expr)
        }
        syn::Expr::Unary(u) => {
            u.attrs.is_empty()
                && matches!(u.op, syn::UnOp::Neg(_))
                && is_pure_guard_operand(&u.expr)
        }
        _ => false,
    }
}

/// Whether a guard operand negates something else than a literal. What is negated may be of
/// a type of its own even where the result is a number, and its `neg` do anything.
fn calls_negation(operand: &syn::Expr) -> bool {
    match strip_parens_ref(operand) {
        syn::Expr::Unary(u) => !matches!(strip_parens_ref(&u.expr), syn::Expr::Lit(_)),
        syn::Expr::Field(f) => calls_negation(&f.base),
        syn::Expr::Reference(r) => calls_negation(&r.expr),
        _ => false,
    }
}

/// The body of a `!=` guard (`is_pure_guard_operand`): operators, casts and negations of
/// guard operands, with no assignment, so nothing the guard compared is written before
/// the comparison under it.
fn is_pure_guard_body(expr: &syn::Expr) -> bool {
    match strip_parens_ref(expr) {
        syn::Expr::Binary(b) => {
            !is_assign_op(&b.op) && is_pure_guard_body(&b.left) && is_pure_guard_body(&b.right)
        }
        syn::Expr::Unary(u) => is_pure_guard_body(&u.expr),
        syn::Expr::Cast(c) => is_pure_guard_body(&c.expr),
        other => is_pure_guard_operand(other),
    }
}

fn is_read_only_slice_method(name: &str) -> bool {
    matches!(
        name,
        "len"
            | "is_empty"
            | "trim"
            | "trim_start"
            | "trim_end"
            | "trim_matches"
            | "trim_start_matches"
            | "trim_end_matches"
            | "to_string"
            | "to_owned"
            | "as_bytes"
            | "as_str"
            | "bytes"
            | "chars"
            | "char_indices"
            | "lines"
            | "split"
            | "rsplit"
            | "split_once"
            | "rsplit_once"
            | "split_inclusive"
            | "split_whitespace"
            | "split_ascii_whitespace"
            | "iter"
            | "starts_with"
            | "ends_with"
            | "contains"
            | "find"
            | "rfind"
            | "strip_prefix"
            | "strip_suffix"
            | "parse"
            | "eq_ignore_ascii_case"
            | "to_ascii_lowercase"
            | "to_ascii_uppercase"
            | "to_lowercase"
            | "to_uppercase"
            | "replace"
            | "replacen"
            | "matches"
            | "rmatches"
            | "first"
            | "last"
            | "get"
            | "windows"
            | "chunks"
            | "chunks_exact"
            | "rchunks"
            | "rchunks_exact"
            | "to_vec"
            | "is_ascii"
            | "is_char_boundary"
    )
}

/// A place made only of variable paths and field accesses (no temporaries, no calls,
/// no `*` derefs, no inner probe sites), so naming it in both branches of an indexed-range
/// probe preserves temporary lifetimes, borrow mode, and evaluation semantics.
fn is_simple_place(expr: &syn::Expr) -> bool {
    if has_conditional_or_skip_attr(expr) {
        return false;
    }
    match expr {
        syn::Expr::Path(e) => e.attrs.is_empty(),
        syn::Expr::Field(e) => e.attrs.is_empty() && is_simple_place(&e.base),
        syn::Expr::Paren(e) => e.attrs.is_empty() && is_simple_place(&e.expr),
        syn::Expr::Group(e) => e.attrs.is_empty() && is_simple_place(&e.expr),
        _ => false,
    }
}

/// Bounds run before the receiver in the probe. Field access can invoke
/// implicit Deref and operators can call user code, even on simple paths.
fn is_pure_range_bound(expr: &syn::Expr) -> bool {
    if has_conditional_or_skip_attr(expr) {
        return false;
    }
    match expr {
        syn::Expr::Lit(e) => e.attrs.is_empty(),
        syn::Expr::Path(e) => e.attrs.is_empty(),
        syn::Expr::Paren(e) => e.attrs.is_empty() && is_pure_range_bound(&e.expr),
        syn::Expr::Group(e) => e.attrs.is_empty() && is_pure_range_bound(&e.expr),
        syn::Expr::Cast(e) => e.attrs.is_empty() && is_pure_range_bound(&e.expr),
        _ => false,
    }
}

impl Finder<'_> {
    fn safe_range_bound(&self, base: &syn::Expr, expr: &syn::Expr) -> bool {
        if is_pure_range_bound(expr) {
            return true;
        }
        if let syn::Expr::Paren(paren) = expr {
            return paren.attrs.is_empty() && self.safe_range_bound(base, &paren.expr);
        }
        // Even primitive addition can panic before an implicit receiver Deref.
        if !matches!(base, syn::Expr::Path(p) if p.qself.is_none() && p.path.get_ident()
            .and_then(|id| self.lookup_binding(&id.to_string())).is_some_and(|b| b.slice_ref))
        {
            return false;
        }
        // Reading the slice reference itself cannot invoke user code. Keep
        // field bounds visible to unchanged-line weakened-test checks.
        if matches!(expr, syn::Expr::Field(_)) && is_simple_place(expr) {
            return true;
        }
        // Keep nested probes for primitive offsets, but never assume that
        // one primitive operand rules out an overloaded Add or Sub.
        let known = |operand: &syn::Expr| match operand {
            syn::Expr::Lit(e) => e.attrs.is_empty() && matches!(e.lit, syn::Lit::Int(_)),
            syn::Expr::Path(e) => {
                e.attrs.is_empty()
                    && e.qself.is_none()
                    && e.path
                        .get_ident()
                        .and_then(|id| self.lookup_binding(&id.to_string()))
                        .is_some_and(|binding| binding.is_usize)
            }
            _ => false,
        };
        matches!(expr, syn::Expr::Binary(e) if e.attrs.is_empty()
            && matches!(e.op, syn::BinOp::Add(_) | syn::BinOp::Sub(_))
            && known(&e.left) && known(&e.right))
    }

    fn try_record_indexed_range(
        &mut self,
        mode: RangeIndexMode,
        outer_start: usize,
        outer_span: Span,
        idx: &syn::ExprIndex,
    ) {
        if self.builds_only() || !idx.attrs.is_empty() || !is_simple_place(&idx.expr) {
            return;
        }
        let syn::Expr::Range(range) = strip_parens_ref(&idx.index) else {
            return;
        };
        let (Some(from), Some(to)) = (&range.start, &range.end) else {
            return;
        };
        if !range.attrs.is_empty()
            || !self.safe_range_bound(&idx.expr, from)
            || !self.safe_range_bound(&idx.expr, to)
        {
            return;
        }
        let (
            Some((base_start, base_end)),
            Some((range_start, lhs_end)),
            Some((rhs_start, range_end)),
            Some((_, outer_end)),
        ) = (
            self.range(idx.expr.span()),
            self.range(from.span()),
            self.range(to.span()),
            self.range(idx.bracket_token.span.close()),
        )
        else {
            return;
        };
        if self.indexed_ranges.contains(&range_start)
            || !in_order(outer_start, base_start)
            || !in_order(base_end, range_start)
            || !in_order(lhs_end, rhs_start)
            || !in_order(range_end, outer_end)
            || self.source[base_start..base_end].contains('\n')
        {
            return;
        }
        self.indexed_ranges.insert(range_start);
        let at = outer_span.start();
        let kind = SiteKind::Range {
            inclusive: matches!(range.limits, syn::RangeLimits::Closed(_)),
            lhs: self.source[range_start..lhs_end].to_string(),
            rhs: self.source[rhs_start..range_end].to_string(),
            gap: (lhs_end, rhs_start),
            index: Some(RangeIndex {
                mode,
                base: self.source[base_start..base_end].to_string(),
                head: (outer_start, range_start),
                close_bracket: (range_end, outer_end),
            }),
        };
        self.add(Site {
            id: 0,
            kind,
            line: at.line,
            column: at.column + 1,
            start: outer_start,
            end: outer_end,
            text: self.source[range_start..range_end].to_string(),
        });
    }
}

/// Whether `arith_op` takes the operator for an assignment (`Some(true)`), for checking it
/// against `is_assign_op`.
#[cfg(test)]
pub(super) fn arith_op_assigns(op: &syn::BinOp) -> Option<bool> {
    arith_op(op).map(|(_, assign)| assign)
}

/// A predicate on expressions.
#[cfg(test)]
pub(super) type ExprPredicate = fn(&syn::Expr) -> bool;

/// The purity predicates of this module, by name, for tests that hold them all to a rule.
#[cfg(test)]
pub(super) fn purity_predicates() -> Vec<(&'static str, ExprPredicate)> {
    vec![
        ("is_plain_place", is_plain_place),
        ("is_pure_capacity_expr", is_pure_capacity_expr),
        ("is_infallible_bound", is_infallible_bound),
        ("is_pure_guard_operand", is_pure_guard_operand),
        ("is_pure_guard_body", is_pure_guard_body),
        ("is_pure_range_bound", is_pure_range_bound),
        ("is_simple_place", is_simple_place),
        ("does_nothing_else", does_nothing_else),
    ]
}
