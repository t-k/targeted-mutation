//! Expressions that have one value in a build, whatever a test does: a mutant that agrees
//! with the original on that value agrees with it always.
//!
//! What is found here only marks a finding as `likely_equivalent`, and only where the tests
//! ran the code and the two agreed. Still, a value that can change must not be taken for a
//! fixed one, or a gap of the tests is waved through. A name stands for a constant only if
//! it is written like one (`O_APPEND`) and nothing in the file makes it something else.

use std::collections::BTreeSet;

use syn::ext::IdentExt;
use syn::visit::{self, Visit};

/// What a file says of its names that matters to whether an expression is fixed.
#[derive(Debug, Default)]
pub(super) struct Names {
    /// Type and `const` parameters: another value in every instantiation.
    params: BTreeSet<String>,
    /// Variables: bound by a `let`, a parameter, a closure or a `for`, and every name in the
    /// patterns of a `match` or `if let`. Whether one of those is a constant instead goes by
    /// what is in scope there, which is not looked up.
    variables: BTreeSet<String>,
    /// Names that are no constants, or not the size functions of the standard library, also
    /// for files that import them: `static mut`, the statics of an `extern` block (other
    /// code may write them), functions called like a size function, a module `mem`, and either of these
    /// names given by a `use .. as ..`, whose origin is not looked up.
    pub(super) not_constant: BTreeSet<String>,
    /// Names of the size functions and of the modules they are in that are not those of
    /// the standard library here.
    not_std: BTreeSet<String>,
    /// Types with a `default` of their own that is not the trait's, and names that may
    /// stand for one.
    own_default: BTreeSet<String>,
}

const SIZE_OF: [&str; 2] = ["size_of", "align_of"];
const SIZE_OF_VAL: [&str; 2] = ["size_of_val", "align_of_val"];

/// Where an expression is: what `Self` and the types around it can be.
#[derive(Clone, Debug, Default)]
pub(super) struct Context {
    /// Inside something with type or `const` parameters, or a trait: types differ from one
    /// instantiation to the next.
    generic: bool,
    /// The name of the type of the `impl` block, and whether it is one type (the block has
    /// no parameters).
    self_name: Option<String>,
    self_is_one: bool,
}

impl Context {
    /// Inside a function with this signature.
    pub(super) fn within(&self, sig: &syn::Signature) -> Context {
        struct Opaque(bool);
        impl<'ast> Visit<'ast> for Opaque {
            fn visit_type_impl_trait(&mut self, _: &'ast syn::TypeImplTrait) {
                self.0 = true;
            }
        }
        let mut opaque = Opaque(false);
        for input in &sig.inputs {
            opaque.visit_fn_arg(input);
        }
        Context {
            generic: self.generic || opaque.0 || has_params(&sig.generics),
            ..self.clone()
        }
    }

    pub(super) fn of_impl(node: &syn::ItemImpl) -> Context {
        let generic = has_params(&node.generics);
        Context {
            generic,
            self_name: last_name(&node.self_ty),
            self_is_one: !generic,
        }
    }

    pub(super) fn of_trait() -> Context {
        Context {
            generic: true,
            ..Context::default()
        }
    }

    /// Whether the types in a comparison here can be others in another instantiation.
    pub(super) fn is_generic(&self) -> bool {
        self.generic
    }
}

/// The names a file defines that stand for no constant where another file uses them.
pub(crate) fn not_constant(file: &syn::File) -> BTreeSet<String> {
    Names::of(file).not_constant
}

/// Whether there is a type or `const` parameter (a lifetime changes no value).
fn has_params(generics: &syn::Generics) -> bool {
    (generics.params.iter()).any(|param| !matches!(param, syn::GenericParam::Lifetime(_)))
}

fn last_name(ty: &syn::Type) -> Option<String> {
    match ty {
        syn::Type::Paren(inner) => last_name(&inner.elem),
        syn::Type::Group(inner) => last_name(&inner.elem),
        syn::Type::Path(path) if path.qself.is_none() => {
            Some(path.path.segments.last()?.ident.unraw().to_string())
        }
        _ => None,
    }
}

fn strip(mut expr: &syn::Expr) -> &syn::Expr {
    while let syn::Expr::Paren(syn::ExprParen {
        expr: inner, attrs, ..
    })
    | syn::Expr::Group(syn::ExprGroup {
        expr: inner, attrs, ..
    }) = expr
        && attrs.is_empty()
    {
        expr = inner;
    }
    expr
}

fn is_size_function(name: &str) -> bool {
    SIZE_OF.contains(&name) || SIZE_OF_VAL.contains(&name)
}

/// Whether a name is written like a constant (`O_APPEND`).
fn like_a_constant(name: &str) -> bool {
    name.contains(|c: char| c.is_ascii_uppercase())
        && (name.chars()).all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

impl Names {
    pub(super) fn of(file: &syn::File) -> Names {
        let mut read = Reader::default();
        read.visit_file(file);
        read.names
    }

    /// Whether `expr` has one value in a build: literals, constants, sizes of types, and
    /// what operators make of them. `Some(true)` if the size of something is in it.
    fn fixed(&self, expr: &syn::Expr, context: &Context) -> Option<bool> {
        match strip(expr) {
            syn::Expr::Lit(lit) if lit.attrs.is_empty() => Some(false),
            syn::Expr::Unary(unary)
                if unary.attrs.is_empty()
                    && matches!(unary.op, syn::UnOp::Neg(_) | syn::UnOp::Not(_)) =>
            {
                self.fixed(&unary.expr, context)
            }
            syn::Expr::Binary(binary)
                if binary.attrs.is_empty() && !super::cfg::is_assign_op(&binary.op) =>
            {
                let left = self.fixed(&binary.left, context)?;
                let right = self.fixed(&binary.right, context)?;
                Some(left | right)
            }
            syn::Expr::Cast(cast) if cast.attrs.is_empty() => {
                self.one_type(&cast.ty, context).then_some(())?;
                self.fixed(&cast.expr, context)
            }
            syn::Expr::Path(path) if path.attrs.is_empty() && path.qself.is_none() => {
                self.constant(&path.path, context)
            }
            syn::Expr::Call(call) if call.attrs.is_empty() => {
                self.size(call, context).then_some(true)
            }
            _ => None,
        }
    }

    fn constant(&self, path: &syn::Path, context: &Context) -> Option<bool> {
        let bare = (path.segments.iter()).all(|segment| segment.arguments.is_none());
        let first = path.segments.first()?.ident.unraw().to_string();
        let name = path.segments.last()?.ident.unraw().to_string();
        let fixed = bare
            && like_a_constant(&name)
            && !self.params.contains(&first)
            && !self.not_constant.contains(&name)
            // Only a plain name can be a variable.
            && (path.segments.len() > 1 || !self.variables.contains(&name))
            && (first != "Self" || context.self_is_one);
        // `usize::BITS` is a size by another name.
        let of_target = path.segments.len() == 2 && matches!(first.as_str(), "usize" | "isize");
        fixed.then_some(of_target)
    }

    /// `size_of::<T>()` of a type that is the same in every call, and `size_of_val(&x)`,
    /// which goes by the type of the variable: a variable has a type of a known size, so
    /// this is never the length of a slice.
    fn size(&self, call: &syn::ExprCall, context: &Context) -> bool {
        let syn::Expr::Path(func) = &*call.func else {
            return false;
        };
        let segments: Vec<_> = func.path.segments.iter().collect();
        let Some(function) = segments.last() else {
            return false;
        };
        let names: Vec<String> = segments.iter().map(|s| s.ident.to_string()).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let ([name] | ["mem", name] | ["std" | "core", "mem", name]) = names[..] else {
            return false;
        };
        if func.qself.is_some() || self.not_std.contains(names[0]) {
            return false;
        }
        match &function.arguments {
            syn::PathArguments::AngleBracketed(list) if SIZE_OF.contains(&name) => {
                call.args.is_empty()
                    && matches!(list.args.first(), Some(syn::GenericArgument::Type(ty))
                        if list.args.len() == 1 && self.one_type(ty, context))
            }
            syn::PathArguments::None if SIZE_OF_VAL.contains(&name) => {
                !context.generic
                    && call.args.len() == 1
                    && matches!(strip(&call.args[0]), syn::Expr::Reference(reference)
                        if matches!(strip(&reference.expr), syn::Expr::Path(path)
                            if path.qself.is_none() && path.path.get_ident().is_some()))
            }
            _ => false,
        }
    }

    /// Whether a type as written is the same one wherever the code is instantiated.
    fn one_type(&self, ty: &syn::Type, context: &Context) -> bool {
        struct Open<'a>(&'a Names, &'a Context, bool);
        impl<'ast> Visit<'ast> for Open<'_> {
            fn visit_ident(&mut self, ident: &'ast proc_macro2::Ident) {
                let name = ident.unraw().to_string();
                self.2 |= self.0.params.contains(&name) || (name == "Self" && !self.1.self_is_one);
            }
            fn visit_type_infer(&mut self, _: &'ast syn::TypeInfer) {
                self.2 = true;
            }
            fn visit_type_macro(&mut self, _: &'ast syn::TypeMacro) {
                self.2 = true;
            }
            fn visit_type_impl_trait(&mut self, _: &'ast syn::TypeImplTrait) {
                self.2 = true;
            }
        }
        let mut open = Open(self, context, false);
        open.visit_type(ty);
        !open.2
    }

    /// Whether both operands of `|` or `^` are fixed.
    pub(super) fn both_fixed(&self, left: &syn::Expr, right: &syn::Expr, at: &Context) -> bool {
        self.fixed(left, at).is_some() && self.fixed(right, at).is_some()
    }

    /// Whether a comparison is between fixed values one of which is a size: what it comes
    /// to is a matter of the target it is built for.
    pub(super) fn compares_sizes(&self, left: &syn::Expr, right: &syn::Expr, at: &Context) -> bool {
        matches!((self.fixed(left, at), self.fixed(right, at)), (Some(a), Some(b)) if a || b)
    }

    /// Whether the body of a function is a call of `Default::default` for the type the
    /// function returns and nothing else, so that `Default::default()` in its place is the
    /// same program.
    pub(super) fn is_default_of(
        &self,
        body: &syn::Expr,
        output: &syn::ReturnType,
        context: &Context,
    ) -> bool {
        let syn::Expr::Call(call) = strip(body) else {
            return false;
        };
        let (syn::Expr::Path(func), syn::ReturnType::Type(_, output)) = (&*call.func, output)
        else {
            return false;
        };
        if !call.attrs.is_empty() || !func.attrs.is_empty() || !call.args.is_empty() {
            return false;
        }
        let names: Vec<String> = (func.path.segments.iter())
            .map(|segment| segment.ident.unraw().to_string())
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let resolved = |name: String| match &context.self_name {
            Some(own) if name == "Self" => own.clone(),
            _ => name,
        };
        let of = match (&func.qself, &names[..]) {
            // The trait's own: whatever is returned.
            (None, ["Default", "default"] | ["std" | "core", "default", "Default", "default"]) => {
                return true;
            }
            (None, [.., of, "default"]) => (*of).to_string(),
            (Some(of), ["default"] | ["Default", "default"]) => match last_name(&of.ty) {
                Some(of) => of,
                None => return false,
            },
            _ => return false,
        };
        let of = resolved(of);
        // A `default` that the type itself has goes before the trait's.
        !self.own_default.contains(&of) && last_name(output).map(resolved) == Some(of)
    }
}

#[derive(Default)]
struct Reader {
    names: Names,
}

impl Reader {
    fn bind(&mut self, pat: &syn::Pat) {
        self.names.variables.extend(names_in(pat));
    }

    fn import(&mut self, tree: &syn::UseTree, path: &mut Vec<String>) {
        let (from, name) = match tree {
            syn::UseTree::Path(inner) => {
                path.push(inner.ident.unraw().to_string());
                self.import(&inner.tree, path);
                path.pop();
                return;
            }
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    self.import(item, path);
                }
                return;
            }
            syn::UseTree::Glob(_) => return,
            syn::UseTree::Name(name) => (&name.ident, &name.ident),
            syn::UseTree::Rename(rename) => (&rename.ident, &rename.rename),
        };
        let (from, name) = (from.unraw().to_string(), name.unraw().to_string());
        let path: Vec<&str> = path.iter().map(String::as_str).collect();
        let of_std = match (&path[..], from.as_str()) {
            (["std" | "core"], "mem") | (["std" | "core", "mem"], "self") => {
                name == "mem" || name == "self"
            }
            (["std" | "core", "mem"], _) => from == name,
            _ => false,
        };
        // `use a::mem::{self}` names `mem`.
        let name = match (name.as_str(), path.last()) {
            ("self", Some(module)) => (*module).to_string(),
            _ => name,
        };
        if matches!(tree, syn::UseTree::Rename(_)) {
            if like_a_constant(&name) || is_size_function(&name) {
                self.names.not_constant.insert(name.clone());
            }
            self.names.own_default.insert(name.clone());
        }
        if !of_std {
            self.names.not_std.insert(name);
        }
    }
}

fn names_in(pat: &syn::Pat) -> Vec<String> {
    struct Idents(Vec<String>);
    impl<'ast> Visit<'ast> for Idents {
        fn visit_pat_ident(&mut self, node: &'ast syn::PatIdent) {
            self.0.push(node.ident.unraw().to_string());
            visit::visit_pat_ident(self, node);
        }
        fn visit_expr(&mut self, _: &'ast syn::Expr) {}
    }
    let mut idents = Idents(vec![]);
    idents.visit_pat(pat);
    idents.0
}

impl<'ast> Visit<'ast> for Reader {
    fn visit_type_param(&mut self, node: &'ast syn::TypeParam) {
        self.names.params.insert(node.ident.unraw().to_string());
        visit::visit_type_param(self, node);
    }
    fn visit_const_param(&mut self, node: &'ast syn::ConstParam) {
        // A parameter is a plain name, like a variable.
        let name = node.ident.unraw().to_string();
        self.names.variables.insert(name.clone());
        self.names.params.insert(name);
        visit::visit_const_param(self, node);
    }
    fn visit_item_static(&mut self, node: &'ast syn::ItemStatic) {
        if !matches!(node.mutability, syn::StaticMutability::None) {
            (self.names.not_constant).insert(node.ident.unraw().to_string());
        }
        visit::visit_item_static(self, node);
    }
    fn visit_foreign_item_static(&mut self, node: &'ast syn::ForeignItemStatic) {
        (self.names.not_constant).insert(node.ident.unraw().to_string());
    }
    fn visit_item_use(&mut self, node: &'ast syn::ItemUse) {
        self.import(&node.tree, &mut vec![]);
    }
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        let name = node.ident.unraw().to_string();
        if name == "mem" {
            self.names.not_constant.insert(name.clone());
        }
        self.names.not_std.insert(name);
        visit::visit_item_mod(self, node);
    }
    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        let name = node.sig.ident.unraw().to_string();
        if is_size_function(&name) {
            self.names.not_constant.insert(name.clone());
        }
        self.names.not_std.insert(name);
        visit::visit_item_fn(self, node);
    }
    fn visit_item_type(&mut self, node: &'ast syn::ItemType) {
        (self.names.own_default).insert(node.ident.unraw().to_string());
        visit::visit_item_type(self, node);
    }
    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        let default = |item: &syn::ImplItem| matches!(item, syn::ImplItem::Fn(method) if method.sig.ident == "default");
        if node.trait_.is_none()
            && node.items.iter().any(default)
            && let Some(name) = last_name(&node.self_ty)
        {
            self.names.own_default.insert(name);
        }
        visit::visit_item_impl(self, node);
    }
    fn visit_fn_arg(&mut self, node: &'ast syn::FnArg) {
        if let syn::FnArg::Typed(typed) = node {
            self.bind(&typed.pat);
        }
        visit::visit_fn_arg(self, node);
    }
    fn visit_local(&mut self, node: &'ast syn::Local) {
        self.bind(&node.pat);
        visit::visit_local(self, node);
    }
    fn visit_expr_for_loop(&mut self, node: &'ast syn::ExprForLoop) {
        self.bind(&node.pat);
        visit::visit_expr_for_loop(self, node);
    }
    fn visit_expr_closure(&mut self, node: &'ast syn::ExprClosure) {
        for pat in &node.inputs {
            self.bind(pat);
        }
        visit::visit_expr_closure(self, node);
    }
    fn visit_arm(&mut self, node: &'ast syn::Arm) {
        self.bind(&node.pat);
        visit::visit_arm(self, node);
    }
    fn visit_expr_let(&mut self, node: &'ast syn::ExprLet) {
        self.bind(&node.pat);
        visit::visit_expr_let(self, node);
    }
}
