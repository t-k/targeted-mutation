//! Shared AST predicates and helpers for witness discovery modules.

use syn::parse::Parser;
use syn::punctuated::Punctuated;
use syn::{Expr, ItemFn, Pat, Token, Type};

/// What a plain function may have besides the plainest signature.
#[derive(Clone, Copy, Default)]
pub(super) struct Allow {
    /// `const fn`.
    pub(super) const_fn: bool,
    /// Lifetime parameters (`fn f<'a>(..)`): a call names none of them.
    pub(super) lifetimes: bool,
}

impl Allow {
    pub(super) const NOTHING: Allow = Allow {
        const_fn: false,
        lifetimes: false,
    };
    pub(super) const CONST: Allow = Allow {
        const_fn: true,
        lifetimes: false,
    };
}

/// Whether a function has a plain, directly callable Rust signature with harmless
/// attributes (`doc`, `inline`, `must_use`): see `plain_signature`.
pub(super) fn is_plain_fn(function: &ItemFn, allow: Allow) -> bool {
    plain_signature(&function.sig, allow)
        && function.attrs.iter().all(|attr| {
            ["doc", "inline", "must_use"]
                .iter()
                .any(|name| attr.path().is_ident(name))
        })
}

/// No generics (but lifetimes where allowed), no `async`/`unsafe`/ABI, no `const` unless
/// allowed: a call with values for its parameters is all it takes.
pub(super) fn plain_signature(signature: &syn::Signature, allow: Allow) -> bool {
    signature
        .generics
        .params
        .iter()
        .all(|param| allow.lifetimes && matches!(param, syn::GenericParam::Lifetime(_)))
        && signature.asyncness.is_none()
        && signature.unsafety.is_none()
        && (allow.const_fn || signature.constness.is_none())
        && signature.abi.is_none()
}

/// Every assertion macro of the standard library: what a test asserts with.
pub(super) const ASSERTION_MACROS: [&str; 6] = [
    "assert",
    "assert_eq",
    "assert_ne",
    "debug_assert",
    "debug_assert_eq",
    "debug_assert_ne",
];

pub(super) fn is_assertion_macro(mac: &syn::Macro) -> bool {
    ASSERTION_MACROS.iter().any(|name| mac.path.is_ident(name))
}

/// An assertion that its first two arguments are equal.
pub(super) fn is_equality_assertion(mac: &syn::Macro) -> bool {
    mac.path.is_ident("assert_eq") || mac.path.is_ident("debug_assert_eq")
}

/// An assertion that its first two arguments differ.
pub(super) fn is_inequality_assertion(mac: &syn::Macro) -> bool {
    mac.path.is_ident("assert_ne") || mac.path.is_ident("debug_assert_ne")
}

/// A test function: one with `#[test]`.
pub(super) fn is_test_fn(function: &ItemFn) -> bool {
    function
        .attrs
        .iter()
        .any(|attr| attr.path().is_ident("test"))
}

/// The function of the file that a call calls: by its name alone, or through `crate::` or
/// `super::` (from a module of tests). Not one of another module or type.
pub(super) fn called_function(call: &syn::ExprCall) -> Option<&syn::Ident> {
    let Expr::Path(path) = call.func.as_ref() else {
        return None;
    };
    if path.qself.is_some() {
        return None;
    }
    let path = &path.path;
    let first = &path.segments.first()?.ident;
    match path.segments.len() {
        1 => path.get_ident(),
        2 if matches!(first.to_string().as_str(), "crate" | "super") => {
            Some(&path.segments.last()?.ident)
        }
        _ => None,
    }
}

/// The calls of functions of the file that the tests of a file make (in `#[test]` functions
/// and in what those contain, assertion macros included), by the name of the function:
/// their arguments, in the order the calls are written.
pub(super) fn test_calls(file: &syn::File) -> std::collections::BTreeMap<String, Vec<Vec<Expr>>> {
    #[derive(Default)]
    struct Calls {
        in_test: bool,
        of: std::collections::BTreeMap<String, Vec<Vec<Expr>>>,
    }
    impl<'ast> syn::visit::Visit<'ast> for Calls {
        fn visit_item_fn(&mut self, function: &'ast ItemFn) {
            let outer = self.in_test;
            self.in_test |= is_test_fn(function);
            syn::visit::visit_item_fn(self, function);
            self.in_test = outer;
        }

        fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
            if !self.in_test {
                return;
            }
            if let Some(name) = called_function(call) {
                self.of
                    .entry(name.to_string())
                    .or_default()
                    .push(call.args.iter().cloned().collect());
            }
            syn::visit::visit_expr_call(self, call);
        }

        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            if self.in_test
                && is_assertion_macro(mac)
                && let Some(args) = parse_macro_exprs(mac)
            {
                for arg in &args {
                    self.visit_expr(arg);
                }
            }
        }
    }
    let mut calls = Calls::default();
    syn::visit::Visit::visit_file(&mut calls, file);
    calls.of
}

/// An integer literal, in parentheses or not, whatever its suffix.
pub(super) fn int_literal(expr: &Expr) -> Option<&syn::LitInt> {
    let Expr::Lit(literal) = unparen(expr) else {
        return None;
    };
    let syn::Lit::Int(integer) = &literal.lit else {
        return None;
    };
    Some(integer)
}

/// The value of an integer literal (no sign).
pub(super) fn unsigned_literal(expr: &Expr) -> Option<u128> {
    int_literal(expr)?.base10_parse().ok()
}

/// The value of an integer literal, negated or not (`-5`, `-(5)`, `(-5)`).
pub(super) fn signed_literal(expr: &Expr) -> Option<i128> {
    let (expr, negative) = match unparen(expr) {
        Expr::Unary(unary) if matches!(unary.op, syn::UnOp::Neg(_)) => (unary.expr.as_ref(), true),
        expr => (expr, false),
    };
    let value = unsigned_literal(expr)?;
    if negative && value == 1_u128 << 127 {
        return Some(i128::MIN);
    }
    let value = i128::try_from(value).ok()?;
    Some(if negative { -value } else { value })
}

/// Peels wrapping parentheses and invisible macro delimiter groups from an expression.
pub(super) fn unparen(mut expr: &Expr) -> &Expr {
    loop {
        expr = match expr {
            Expr::Paren(paren) => &paren.expr,
            Expr::Group(group) => &group.expr,
            _ => return expr,
        };
    }
}

/// Extracts a single unqualified identifier from a plain type path (`u32`, `Entry`, etc.).
pub(super) fn type_name(ty: &Type) -> Option<&syn::Ident> {
    let Type::Path(named) = ty else { return None };
    named
        .qself
        .is_none()
        .then(|| named.path.get_ident())
        .flatten()
}

/// Extracts a plain identifier binding pattern (`x`, `mut x`), rejecting `ref` and subpatterns.
pub(super) fn ident_binding(pattern: &Pat) -> Option<&syn::Ident> {
    let Pat::Ident(binding) = pattern else {
        return None;
    };
    (binding.by_ref.is_none() && binding.subpat.is_none()).then_some(&binding.ident)
}

/// Extracts an immutable plain identifier binding pattern (`x`), rejecting `mut`, `ref`, and subpatterns.
pub(super) fn immutable_binding(pattern: &Pat) -> Option<&syn::Ident> {
    let Pat::Ident(binding) = pattern else {
        return None;
    };
    (binding.by_ref.is_none() && binding.mutability.is_none() && binding.subpat.is_none())
        .then_some(&binding.ident)
}

/// Extracts an unqualified identifier from a direct path expression without peeling parentheses.
pub(super) fn path_ident(expr: &Expr) -> Option<&syn::Ident> {
    let Expr::Path(path) = expr else { return None };
    path.qself
        .is_none()
        .then(|| path.path.get_ident())
        .flatten()
}

/// Extracts an unqualified identifier from a path expression after peeling parentheses/groups.
pub(super) fn unparen_path_ident(expr: &Expr) -> Option<&syn::Ident> {
    path_ident(unparen(expr))
}

/// Whether an identifier names one of Rust's built-in integer primitive types.
pub(super) fn is_integer_type_name(name: &syn::Ident) -> bool {
    matches!(
        name.to_string().as_str(),
        "i8" | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
    )
}

/// Parses comma-separated expression arguments inside a macro invocation.
pub(super) fn parse_macro_exprs(mac: &syn::Macro) -> Option<Punctuated<Expr, Token![,]>> {
    Punctuated::<Expr, Token![,]>::parse_terminated
        .parse2(mac.tokens.clone())
        .ok()
}
