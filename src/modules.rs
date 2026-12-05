//! Resolve explicit Rust module declarations from a Cargo target's source root.

use std::path::{Path, PathBuf};

use syn::ext::IdentExt;
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{Attribute, LitStr, Meta, Token};

use crate::instrument::{cfg_possible_without_test, is_skipped, is_test_only};

pub(crate) struct Module {
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) directory: PathBuf,
    /// Eligible for mutation instrumentation (`!is_skipped && !is_test_only`, and an actual module/`include!`).
    pub(crate) production: bool,
    /// Referenced by non-test compilation (`!is_test_only`, including `#[mutants::skip]` modules and `include_str!`/`include_bytes!`).
    pub(crate) non_test: bool,
    /// True for `mod` and `include!` (whose contents can declare further Rust submodules); false for `include_str!`/`include_bytes!`.
    pub(crate) is_module: bool,
    /// The file is named where it is used, by a `#[path]` or an include, rather than found
    /// by the name of a module: what an include elsewhere could also name.
    pub(crate) named: bool,
}

fn production(attrs: &[Attribute]) -> bool {
    !is_skipped(attrs) && !is_test_only(attrs)
}

fn non_test(attrs: &[Attribute]) -> bool {
    !is_test_only(attrs)
}

pub(crate) struct ExternalScan {
    pub(crate) modules: Vec<Module>,
    /// True when an `include!`, `include_str!`, or `include_bytes!` outside `#[cfg(test)]`
    /// used a macro/expression argument that could not be resolved statically.
    pub(crate) has_unresolvable_non_test_include: bool,
    /// True when an `include!` of the production code names its file by an expression
    /// that cannot be followed (such as an environment variable a build script sets): it
    /// may be any file of the package. One under `OUT_DIR`, where generated code goes, is
    /// never a source file, and does not count.
    pub(crate) unresolved_production_include: bool,
}

/// Whether an include that cannot be followed could include a source file: not one whose
/// argument starts from `OUT_DIR`.
fn may_include_a_source(tokens: &proc_macro2::TokenStream) -> bool {
    !tokens.to_string().contains("\"OUT_DIR\"")
}

/// The name of the built-in include macro a macro path names: `include`, `include_str` or
/// `include_bytes`, by itself or by its path in `std` or `core` (`std::include!`,
/// `::core::include!`).
fn builtin_include(path: &syn::Path) -> Option<String> {
    let name = path.segments.last()?.ident.to_string();
    if !matches!(name.as_str(), "include" | "include_str" | "include_bytes") {
        return None;
    }
    match path.segments.len() {
        1 if path.leading_colon.is_none() => Some(name),
        2 if matches!(path.segments[0].ident.to_string().as_str(), "std" | "core") => Some(name),
        _ => None,
    }
}

fn eval_include_tokens(
    tokens: proc_macro2::TokenStream,
    file_dir: &Path,
    manifest_dir: Option<&Path>,
) -> Option<PathBuf> {
    let expr: syn::Expr = syn::parse::Parser::parse2(
        |input: syn::parse::ParseStream<'_>| -> syn::Result<syn::Expr> {
            let e: syn::Expr = input.parse()?;
            let _ = input.parse::<Token![,]>();
            if !input.is_empty() {
                return Err(input.error("trailing tokens in include argument"));
            }
            Ok(e)
        },
        tokens,
    )
    .ok()?;
    eval_path_expr(&expr, file_dir, manifest_dir)
}

fn eval_include_arg(
    mac: &syn::Macro,
    file_dir: &Path,
    manifest_dir: Option<&Path>,
) -> Option<PathBuf> {
    eval_include_tokens(mac.tokens.clone(), file_dir, manifest_dir)
}

/// The files a module declaration can name, each with whether a non-test build can
/// select it: one per `#[path]` (also inside `cfg_attr`), and the default ones unless a
/// `#[path]` replaces them in every build.
fn module_alternatives(attrs: &[Attribute]) -> Vec<(Option<PathBuf>, bool)> {
    let mut alternatives = Vec::new();
    let mut default = true;
    let mut defaults_in_production = true;
    for attr in attrs {
        default &= !attr.path().is_ident("path");
        defaults_in_production &= !path_alternatives(&attr.meta, true, true, &mut alternatives);
    }
    if default {
        alternatives.push((None, defaults_in_production));
    }
    alternatives
}

/// Where a file reads its modules from, and what is known of the place a declaration
/// is at: the inline modules around it, and whether it is production code.
struct Place<'a> {
    file_dir: &'a Path,
    manifest_dir: Option<&'a Path>,
    directory: &'a Path,
    inline: Vec<PathBuf>,
    active: bool,
    non_test_active: bool,
    /// Set when a production `include!` here cannot be followed (`ExternalScan`).
    unresolved_production_include: bool,
}

impl Place<'_> {
    /// The module `mod name;` declares here, for one of its alternatives.
    fn external(&self, name: &str, named: Option<PathBuf>, alt_non_test: bool) -> Module {
        let base = if named.is_some() && self.inline.is_empty() {
            self.file_dir.to_path_buf()
        } else {
            let mut base = self.directory.to_path_buf();
            for part in &self.inline {
                base.push(part);
            }
            base
        };
        let by_path = named.is_some();
        let (paths, directory) = if let Some(relative) = named {
            let file = base.join(relative);
            let directory = file.parent().unwrap_or(&base).to_path_buf();
            (vec![file], directory)
        } else {
            let directory = base.join(name);
            (
                vec![base.join(format!("{name}.rs")), directory.join("mod.rs")],
                directory,
            )
        };
        Module {
            paths,
            directory,
            production: self.active && alt_non_test,
            non_test: self.non_test_active && alt_non_test,
            is_module: true,
            named: by_path,
        }
    }

    fn within<T>(&mut self, attrs: &[Attribute], child: impl FnOnce(&mut Self) -> T) -> T {
        let (active, non_test_active) = (self.active, self.non_test_active);
        self.active &= production(attrs);
        self.non_test_active &= non_test(attrs);
        let result = child(self);
        self.active = active;
        self.non_test_active = non_test_active;
        result
    }
}

/// The modules and includes in the tokens of a macro invocation.
///
/// What a macro makes of its tokens is not known here, but a `mod name;` in them is a
/// module declaration in every macro that passes its items through (`cfg_if!`, a macro
/// that wraps items in attributes), and the file it names is resolved from the file of
/// the invocation, like one written outside of any macro. Taking the tokens for a
/// declaration that the macro does not make costs little: a file that no build compiles
/// is reported as not built. Missing one that it does make hides the file's changes.
///
/// Attributes are read where they can be: before the declaration, and before a block
/// (`if #[cfg(test)] { mod tests; }`). A condition that cannot be evaluated (`cfg(unix)`)
/// leaves the module as production code, as it does outside of a macro.
fn scan_macro_tokens(
    tokens: proc_macro2::TokenStream,
    place: &mut Place<'_>,
    out: &mut Vec<Module>,
    has_unresolvable_non_test_include: &mut bool,
) {
    use proc_macro2::{Delimiter, TokenTree};
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    let is_punct = |tree: Option<&TokenTree>, wanted: char| matches!(tree, Some(TokenTree::Punct(p)) if p.as_char() == wanted);
    // Outer attributes read just before the token at hand.
    let mut attrs: Vec<Attribute> = Vec::new();
    let mut i = 0;
    while i < trees.len() {
        match &trees[i] {
            TokenTree::Punct(hash) if hash.as_char() == '#' => {
                if let Some(TokenTree::Group(group)) = trees.get(i + 1)
                    && group.delimiter() == Delimiter::Bracket
                {
                    let attr: proc_macro2::TokenStream = trees[i..i + 2].iter().cloned().collect();
                    if let Ok(parsed) = syn::parse::Parser::parse2(Attribute::parse_outer, attr) {
                        attrs.extend(parsed);
                    }
                    i += 2;
                    continue;
                }
                attrs.clear();
            }
            TokenTree::Ident(ident) => {
                let name = ident.to_string();
                let after_path =
                    i >= 2 && is_punct(trees.get(i - 1), ':') && is_punct(trees.get(i - 2), ':');
                // `std::include!`, `::core::include!`: the built-in macros by their paths.
                let of_std = after_path
                    && i >= 3
                    && matches!(trees.get(i - 3), Some(TokenTree::Ident(root)) if root == "std" || root == "core")
                    && !(i >= 6
                        && is_punct(trees.get(i - 4), ':')
                        && matches!(trees.get(i - 6), Some(TokenTree::Ident(_))));
                match name.as_str() {
                    // A visibility between the attributes and the declaration.
                    "pub" => {
                        i += 1;
                        if matches!(trees.get(i), Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis)
                        {
                            i += 1;
                        }
                        continue;
                    }
                    // The rules of a macro are resolved where it is used, not here.
                    "macro_rules" if is_punct(trees.get(i + 1), '!') => {
                        let body = trees[i + 2..]
                            .iter()
                            .position(|tree| matches!(tree, TokenTree::Group(_)));
                        i += 2 + body.map_or(0, |at| at + 1);
                        attrs.clear();
                        continue;
                    }
                    "mod" => {
                        if let Some(TokenTree::Ident(module)) = trees.get(i + 1) {
                            let module = module.unraw().to_string();
                            if is_punct(trees.get(i + 2), ';') {
                                let declared = std::mem::take(&mut attrs);
                                place.within(&declared, |place| {
                                    for (named, alt_non_test) in module_alternatives(&declared) {
                                        out.push(place.external(&module, named, alt_non_test));
                                    }
                                });
                                i += 3;
                                continue;
                            }
                            if let Some(TokenTree::Group(body)) = trees.get(i + 2)
                                && body.delimiter() == Delimiter::Brace
                            {
                                let declared = std::mem::take(&mut attrs);
                                place.within(&declared, |place| {
                                    for (named, alt_non_test) in module_alternatives(&declared) {
                                        place
                                            .inline
                                            .push(named.unwrap_or_else(|| PathBuf::from(&module)));
                                        let (active, non_test_active) =
                                            (place.active, place.non_test_active);
                                        place.active &= alt_non_test;
                                        place.non_test_active &= alt_non_test;
                                        scan_macro_tokens(
                                            body.stream(),
                                            place,
                                            out,
                                            has_unresolvable_non_test_include,
                                        );
                                        place.active = active;
                                        place.non_test_active = non_test_active;
                                        place.inline.pop();
                                    }
                                });
                                i += 3;
                                continue;
                            }
                        }
                    }
                    "include" | "include_str" | "include_bytes"
                        if (!after_path || of_std) && is_punct(trees.get(i + 1), '!') =>
                    {
                        if let Some(TokenTree::Group(group)) = trees.get(i + 2) {
                            let is_mod = name == "include";
                            if let Some(file) = eval_include_tokens(
                                group.stream(),
                                place.file_dir,
                                place.manifest_dir,
                            ) {
                                let directory =
                                    file.parent().unwrap_or(place.file_dir).to_path_buf();
                                out.push(Module {
                                    paths: vec![file],
                                    directory,
                                    production: is_mod && place.active,
                                    non_test: place.non_test_active,
                                    is_module: is_mod,
                                    named: true,
                                });
                            } else if may_include_a_source(&group.stream()) {
                                if place.non_test_active {
                                    *has_unresolvable_non_test_include = true;
                                }
                                if is_mod && place.active {
                                    place.unresolved_production_include = true;
                                }
                            }
                            attrs.clear();
                            i += 3;
                            continue;
                        }
                    }
                    _ => {}
                }
                attrs.clear();
            }
            TokenTree::Group(group) => {
                // Attributes before a block are the condition of what is in it
                // (`cfg_if!`); before anything else in a group they are not read.
                let of_block = if group.delimiter() == Delimiter::Brace {
                    std::mem::take(&mut attrs)
                } else {
                    attrs.clear();
                    Vec::new()
                };
                place.within(&of_block, |place| {
                    scan_macro_tokens(
                        group.stream(),
                        place,
                        out,
                        has_unresolvable_non_test_include,
                    )
                });
            }
            _ => attrs.clear(),
        }
        i += 1;
    }
}

fn eval_path_expr(
    expr: &syn::Expr,
    file_dir: &Path,
    manifest_dir: Option<&Path>,
) -> Option<PathBuf> {
    match expr {
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(s),
            ..
        }) => Some(file_dir.join(s.value())),
        syn::Expr::Macro(em) if em.mac.path.is_ident("concat") => {
            let args = em
                .mac
                .parse_body_with(Punctuated::<syn::Expr, Token![,]>::parse_terminated)
                .ok()?;
            let mut base: Option<PathBuf> = None;
            let mut text = String::new();
            for (idx, arg) in args.iter().enumerate() {
                if idx == 0
                    && let syn::Expr::Macro(inner) = arg
                    && inner.mac.path.is_ident("env")
                    && let Ok(var) = inner.mac.parse_body::<LitStr>()
                    && var.value() == "CARGO_MANIFEST_DIR"
                {
                    base = Some(manifest_dir?.to_path_buf());
                    continue;
                }
                match arg {
                    syn::Expr::Lit(syn::ExprLit { lit, .. }) => match lit {
                        syn::Lit::Str(s) => text.push_str(&s.value()),
                        syn::Lit::Char(c) => text.push(c.value()),
                        syn::Lit::Int(i) => text.push_str(i.base10_digits()),
                        syn::Lit::Bool(b) => text.push_str(if b.value { "true" } else { "false" }),
                        _ => return None,
                    },
                    _ => return None,
                }
            }
            if let Some(manifest) = base {
                let trimmed = text.trim_start_matches(['/', '\\']);
                Some(manifest.join(trimmed))
            } else {
                Some(file_dir.join(text))
            }
        }
        _ => None,
    }
}

#[cfg(test)]
pub(crate) fn external(source: &str, file: &Path, directory: &Path) -> Vec<Module> {
    external_with_manifest(source, file, directory, None).modules
}

pub(crate) fn external_with_manifest(
    source: &str,
    file: &Path,
    directory: &Path,
    manifest_dir: Option<&Path>,
) -> ExternalScan {
    // An explicit module or a recognized include must contain its keyword or macro name.
    // Matches in comments and literals still go through the parser.
    if !source.contains("mod") && !source.contains("include") {
        return ExternalScan {
            modules: vec![],
            has_unresolvable_non_test_include: false,
            unresolved_production_include: false,
        };
    }
    let Ok(parsed) = syn::parse_file(source) else {
        return ExternalScan {
            modules: vec![],
            has_unresolvable_non_test_include: false,
            unresolved_production_include: false,
        };
    };
    struct Modules<'a> {
        file_dir: &'a Path,
        manifest_dir: Option<&'a Path>,
        inline: Vec<PathBuf>,
        directory: &'a Path,
        active: bool,
        non_test_active: bool,
        result: Vec<Module>,
        has_unresolvable_non_test_include: bool,
        unresolved_production_include: bool,
    }

    impl<'a> Modules<'a> {
        fn place(&self) -> Place<'a> {
            Place {
                file_dir: self.file_dir,
                manifest_dir: self.manifest_dir,
                directory: self.directory,
                inline: self.inline.clone(),
                active: self.active,
                non_test_active: self.non_test_active,
                unresolved_production_include: false,
            }
        }

        fn visit_in(&mut self, attrs: &[Attribute], child: impl FnOnce(&mut Self)) {
            let prev_active = self.active;
            let prev_non_test = self.non_test_active;
            self.active &= production(attrs);
            self.non_test_active &= non_test(attrs);
            child(self);
            self.active = prev_active;
            self.non_test_active = prev_non_test;
        }
    }

    macro_rules! visit_with_attrs {
        ($method:ident, $ty:ident) => {
            fn $method(&mut self, node: &'ast syn::$ty) {
                self.visit_in(&node.attrs, |finder| visit::$method(finder, node));
            }
        };
    }

    impl<'ast> Visit<'ast> for Modules<'ast> {
        visit_with_attrs!(visit_item_const, ItemConst);
        visit_with_attrs!(visit_item_fn, ItemFn);
        visit_with_attrs!(visit_item_impl, ItemImpl);
        visit_with_attrs!(visit_item_macro, ItemMacro);
        visit_with_attrs!(visit_item_static, ItemStatic);
        visit_with_attrs!(visit_item_trait, ItemTrait);
        visit_with_attrs!(visit_impl_item_const, ImplItemConst);
        visit_with_attrs!(visit_impl_item_fn, ImplItemFn);
        visit_with_attrs!(visit_trait_item_const, TraitItemConst);
        visit_with_attrs!(visit_trait_item_fn, TraitItemFn);
        visit_with_attrs!(visit_stmt_macro, StmtMacro);
        visit_with_attrs!(visit_expr_macro, ExprMacro);
        visit_with_attrs!(visit_local, Local);
        visit_with_attrs!(visit_arm, Arm);
        visit_with_attrs!(visit_field_value, FieldValue);

        fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
            let alternatives = module_alternatives(&node.attrs);
            let name = node.ident.unraw().to_string();
            self.visit_in(&node.attrs, |finder| {
                for (named, alt_non_test) in alternatives {
                    if node.content.is_some() {
                        finder
                            .inline
                            .push(named.unwrap_or_else(|| PathBuf::from(&name)));
                        let active = finder.active;
                        let non_test_active = finder.non_test_active;
                        finder.active &= alt_non_test;
                        finder.non_test_active &= alt_non_test;
                        visit::visit_item_mod(finder, node);
                        finder.active = active;
                        finder.non_test_active = non_test_active;
                        finder.inline.pop();
                        continue;
                    }
                    let module = finder.place().external(&name, named, alt_non_test);
                    finder.result.push(module);
                }
            });
        }

        fn visit_macro(&mut self, node: &'ast syn::Macro) {
            let builtin = builtin_include(&node.path);
            if builtin.as_deref() == Some("include") {
                if let Some(file) = eval_include_arg(node, self.file_dir, self.manifest_dir) {
                    let directory = file.parent().unwrap_or(self.file_dir).to_path_buf();
                    self.result.push(Module {
                        paths: vec![file],
                        directory,
                        production: self.active,
                        non_test: self.non_test_active,
                        is_module: true,
                        named: true,
                    });
                } else if may_include_a_source(&node.tokens) {
                    if self.non_test_active {
                        self.has_unresolvable_non_test_include = true;
                    }
                    if self.active {
                        self.unresolved_production_include = true;
                    }
                }
            } else if builtin.is_some() {
                if let Some(file) = eval_include_arg(node, self.file_dir, self.manifest_dir) {
                    let directory = file.parent().unwrap_or(self.file_dir).to_path_buf();
                    self.result.push(Module {
                        paths: vec![file],
                        directory,
                        production: false,
                        non_test: self.non_test_active,
                        is_module: false,
                        named: true,
                    });
                } else if self.non_test_active && may_include_a_source(&node.tokens) {
                    self.has_unresolvable_non_test_include = true;
                }
            } else if !node.path.is_ident("macro_rules") {
                let mut place = self.place();
                scan_macro_tokens(
                    node.tokens.clone(),
                    &mut place,
                    &mut self.result,
                    &mut self.has_unresolvable_non_test_include,
                );
                self.unresolved_production_include |= place.unresolved_production_include;
            }
        }
    }

    let mut modules = Modules {
        file_dir: file.parent().unwrap_or(Path::new(".")),
        manifest_dir,
        inline: vec![],
        directory,
        active: production(&parsed.attrs),
        non_test_active: non_test(&parsed.attrs),
        result: vec![],
        has_unresolvable_non_test_include: false,
        unresolved_production_include: false,
    };
    modules.visit_file(&parsed);
    ExternalScan {
        modules: modules.result,
        has_unresolvable_non_test_include: modules.has_unresolvable_non_test_include,
        unresolved_production_include: modules.unresolved_production_include,
    }
}

// Record every potential path, along with whether the non-test build can
// select it. Return whether this attribute overrides the default in all
// non-test builds.
fn path_alternatives(
    meta: &Meta,
    possible: bool,
    certain: bool,
    paths: &mut Vec<(Option<PathBuf>, bool)>,
) -> bool {
    match meta {
        Meta::NameValue(value) if value.path.is_ident("path") => {
            if let syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(path),
                ..
            }) = &value.value
            {
                paths.push((Some(PathBuf::from(path.value())), possible));
                return certain;
            }
        }
        Meta::List(list) if list.path.is_ident("cfg_attr") => {
            if let Ok(parts) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                && let Some(condition) = parts.first()
            {
                let possible = possible && cfg_possible_without_test(condition, true);
                let certain = certain && !cfg_possible_without_test(condition, false);
                let mut overrides = false;
                for attr in parts.iter().skip(1) {
                    overrides |= path_alternatives(attr, possible, certain, paths);
                }
                return overrides;
            }
        }
        _ => {}
    }
    false
}

#[cfg(test)]
#[test]
fn module_edges_match_the_coverage_table() {
    for row in include_str!("../tests/data/shared-source-modules.pict.tsv")
        .lines()
        .skip(1)
    {
        let fields: Vec<_> = row.split('\t').collect();
        let [kind, visible, location] = fields.as_slice() else {
            panic!("invalid PICT row: {row}");
        };
        let contents = match *kind {
            "absent" => "fn sample() { let π = 1; }",
            "default" => "mod child;",
            "raw" => "mod r#type;",
            "path" => r#"#[path = "generated.rs"] mod child;"#,
            "include" => r#"include!(r"extra.rs");"#,
            "macro" => "macro_rules! sample { () => { mod hidden; include!(\"hidden.rs\"); } }",
            _ => panic!("{row}"),
        };
        let attr = if *visible == "test-only" {
            "#[cfg(test)]"
        } else {
            ""
        };
        let source = match *location {
            "top" => format!("{}\n{contents}", attr.replace("#[", "#![")),
            "inline" => format!("{attr} mod outer {{ {contents} }}"),
            "function" => format!("{attr} fn wrapper() {{ {contents} }}"),
            _ => panic!("{row}"),
        };
        let file = Path::new("src/nested.rs");
        let directory = Path::new("src/nested");
        let edges = external(&source, file, directory);
        if matches!(*kind, "absent" | "macro") {
            assert!(edges.is_empty(), "{row}");
            continue;
        }
        let base = if *location == "inline" {
            directory.join("outer")
        } else {
            directory.to_path_buf()
        };
        let paths = match *kind {
            "default" => vec![base.join("child.rs"), base.join("child/mod.rs")],
            "raw" => vec![base.join("type.rs"), base.join("type/mod.rs")],
            "path" if *location == "inline" => vec![base.join("generated.rs")],
            "path" => vec![PathBuf::from("src/generated.rs")],
            "include" => vec![PathBuf::from("src/extra.rs")],
            _ => panic!("{row}"),
        };
        assert_eq!(edges.len(), 1, "{row}");
        assert_eq!(edges[0].paths, paths, "{row}");
        assert_eq!(edges[0].production, *visible == "production", "{row}");
    }
}

#[cfg(test)]
#[test]
fn attributes_decide_which_files_a_module_has_and_which_are_production() {
    // The candidate files of one module, and whether a non-test build can have it.
    type Edge<'a> = (&'a [&'a str], bool);
    let default = ["src/nested/child.rs", "src/nested/child/mod.rs"];
    let rows: &[(&str, &[Edge])] = &[
        // What is marked as not to be mutated is not production code.
        ("#[mutants::skip] mod child;", &[(&default, false)]),
        ("#![mutants::skip]\nmod child;", &[(&default, false)]),
        // A test-only item does not hide the modules declared after it.
        ("#[cfg(test)] fn only() {} mod child;", &[(&default, true)]),
        // A path given only to the test build leaves the default one to production.
        (
            r#"#[cfg_attr(test, path = "t.rs")] mod child;"#,
            &[(&["src/t.rs"], false), (&default, true)],
        ),
        // One that every non-test build has takes the default one from production.
        (
            r#"#[cfg_attr(not(test), path = "p.rs")] mod child;"#,
            &[(&["src/p.rs"], true), (&default, false)],
        ),
        // One that some build may have leaves both.
        (
            r#"#[cfg_attr(unix, path = "u.rs")] mod child;"#,
            &[(&["src/u.rs"], true), (&default, true)],
        ),
        // A condition inside another holds only where both do.
        (
            r#"#[cfg_attr(test, cfg_attr(unix, path = "n.rs"))] mod child;"#,
            &[(&["src/n.rs"], false), (&default, true)],
        ),
        (
            r#"#[cfg_attr(unix, cfg_attr(not(test), path = "m.rs"))] mod child;"#,
            &[(&["src/m.rs"], true), (&default, true)],
        ),
        // Each directory of an inline module is followed with its own condition.
        (
            r#"#[cfg_attr(test, path = "t")] mod outer { mod child; }"#,
            &[
                (
                    &["src/nested/t/child.rs", "src/nested/t/child/mod.rs"],
                    false,
                ),
                (
                    &["src/nested/outer/child.rs", "src/nested/outer/child/mod.rs"],
                    true,
                ),
            ],
        ),
        // Only `path` names a file, and only as an attribute of its own or of `cfg_attr`.
        (r#"#[doc = "x.rs"] mod child;"#, &[(&default, true)]),
        (
            r#"#[serde(rename = "a", path = "x.rs")] mod child;"#,
            &[(&default, true)],
        ),
    ];
    for (source, expected) in rows {
        let edges: Vec<(Vec<PathBuf>, bool)> =
            external(source, Path::new("src/nested.rs"), Path::new("src/nested"))
                .into_iter()
                .map(|module| (module.paths, module.production))
                .collect();
        let expected: Vec<(Vec<PathBuf>, bool)> = expected
            .iter()
            .map(|(paths, production)| (paths.iter().map(PathBuf::from).collect(), *production))
            .collect();
        assert_eq!(edges, expected, "{source}");
    }

    // `#[mutants::skip]` disables instrumentation (`production == false`) while keeping
    // `non_test == true` (`is_module == true`), and `include_str!`/`include_bytes!` track
    // `non_test` (`is_module == false`) unless gated by `#[cfg(test)]`.
    let skip_edges = external(
        "#[mutants::skip] mod child;\npub const A: &str = include_str!(\"helpers.rs\");\n#[cfg(test)] const B: &[u8] = include_bytes!(\"test_only.bin\");",
        Path::new("src/lib.rs"),
        Path::new("src"),
    );
    assert_eq!(skip_edges.len(), 3);
    assert!(!skip_edges[0].production && skip_edges[0].non_test && skip_edges[0].is_module);
    assert!(!skip_edges[1].production && skip_edges[1].non_test && !skip_edges[1].is_module);
    assert!(!skip_edges[2].production && !skip_edges[2].non_test && !skip_edges[2].is_module);

    let concat_scan = external_with_manifest(
        r#"
pub const A: &str = include_str!(concat!("helpers", ".rs"));
pub const B: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/data.rs"));
"#,
        Path::new("/ws/src/lib.rs"),
        Path::new("/ws/src"),
        Some(Path::new("/ws")),
    );
    assert!(!concat_scan.has_unresolvable_non_test_include);
    assert_eq!(concat_scan.modules.len(), 2);
    assert_eq!(
        concat_scan.modules[0].paths,
        [PathBuf::from("/ws/src/helpers.rs")]
    );
    assert_eq!(
        concat_scan.modules[1].paths,
        [PathBuf::from("/ws/src/data.rs")]
    );

    let unres_scan = external_with_manifest(
        r#"pub const C: &str = include_str!(env!("DYNAMIC_PATH"));"#,
        Path::new("/ws/src/lib.rs"),
        Path::new("/ws/src"),
        Some(Path::new("/ws")),
    );
    assert!(unres_scan.has_unresolvable_non_test_include);
    // `include_str!` reads no code; an `include!` may, unless it is of generated code.
    assert!(!unres_scan.unresolved_production_include);
    for (source, may_be_a_source) in [
        (
            r#"include!(concat!(env!("CARGO_MANIFEST_DIR"), env!("RULES")));"#,
            true,
        ),
        (
            r#"include!(concat!(env!("OUT_DIR"), "/generated.rs"));"#,
            false,
        ),
        (r#"#[cfg(test)] include!(env!("RULES"));"#, false),
        (
            r#"cfg_if::cfg_if! { if #[cfg(unix)] { include!(env!("RULES")); } }"#,
            true,
        ),
    ] {
        let scan = external_with_manifest(
            source,
            Path::new("/ws/src/lib.rs"),
            Path::new("/ws/src"),
            Some(Path::new("/ws")),
        );
        assert_eq!(
            scan.unresolved_production_include, may_be_a_source,
            "{source}"
        );
    }
    // Generated code is not a source file of the package, for the older flag either.
    let generated = external_with_manifest(
        r#"include!(concat!(env!("OUT_DIR"), "/generated.rs"));"#,
        Path::new("/ws/src/lib.rs"),
        Path::new("/ws/src"),
        Some(Path::new("/ws")),
    );
    assert!(!generated.has_unresolvable_non_test_include);
}

#[cfg(test)]
#[test]
fn the_include_macros_are_followed_by_their_full_paths_too() {
    for source in [
        r#"std::include!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/rules.rs"));"#,
        r#"::std::include!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/rules.rs"));"#,
        r#"core::include!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/rules.rs"));"#,
        r#"cfg_if::cfg_if! { if #[cfg(unix)] { ::core::include!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/rules.rs")); } }"#,
    ] {
        let scan = external_with_manifest(
            source,
            Path::new("/ws/src/lib.rs"),
            Path::new("/ws/src"),
            Some(Path::new("/ws")),
        );
        assert_eq!(scan.modules.len(), 1, "{source}");
        assert_eq!(
            scan.modules[0].paths,
            [PathBuf::from("/ws/src/rules.rs")],
            "{source}"
        );
        assert!(
            scan.modules[0].production && scan.modules[0].is_module,
            "{source}"
        );
    }
    for source in [
        r#"pub const D: &str = std::include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/data.txt"));"#,
        r#"pub const D: &[u8] = ::core::include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/data.txt"));"#,
    ] {
        let scan = external_with_manifest(
            source,
            Path::new("/ws/src/lib.rs"),
            Path::new("/ws/src"),
            Some(Path::new("/ws")),
        );
        assert_eq!(scan.modules.len(), 1, "{source}");
        assert!(!scan.modules[0].is_module, "{source}");
    }
    // An unresolved one by its full path counts as one.
    let scan = external_with_manifest(
        r#"std::include!(env!("RULES"));"#,
        Path::new("/ws/src/lib.rs"),
        Path::new("/ws/src"),
        Some(Path::new("/ws")),
    );
    assert!(scan.unresolved_production_include);
    // Another crate's macro of the same name is not the built-in one.
    let scan = external_with_manifest(
        r#"other::include!("rules.rs");"#,
        Path::new("/ws/src/lib.rs"),
        Path::new("/ws/src"),
        Some(Path::new("/ws")),
    );
    assert!(scan.modules.is_empty());
}

#[cfg(test)]
#[test]
fn modules_declared_in_the_tokens_of_a_macro_are_followed() {
    // (paths, production, non_test) of each edge.
    type Edge<'a> = (&'a [&'a str], bool, bool);
    let child = ["src/nested/child.rs", "src/nested/child/mod.rs"];
    let unix = ["src/nested/unix.rs", "src/nested/unix/mod.rs"];
    let windows = ["src/nested/windows.rs", "src/nested/windows/mod.rs"];
    let rows: &[(&str, &[Edge])] = &[
        // The shape of `cfg_if!`: both arms, since the condition is not evaluated.
        (
            "cfg_if::cfg_if! { if #[cfg(unix)] { mod unix; } else { mod windows; } }",
            &[(&unix, true, true), (&windows, true, true)],
        ),
        // Items passed through a macro, with a visibility and a use beside them.
        (
            "items! { pub(crate) mod child; pub use child::limit; }",
            &[(&child, true, true)],
        ),
        ("items!(mod r#child;);", &[(&child, true, true)]),
        // A condition on the arm, or on the declaration, that only tests meet.
        (
            "cfg_if! { if #[cfg(test)] { mod child; } else { mod unix; } }",
            &[(&child, false, false), (&unix, true, true)],
        ),
        (
            "items! { #[cfg(test)] mod child; }",
            &[(&child, false, false)],
        ),
        (
            "items! { #[cfg(test)] pub mod child; mod unix; }",
            &[(&child, false, false), (&unix, true, true)],
        ),
        // Not to be mutated is not production code, and is still part of the program.
        (
            "items! { #[mutants::skip] mod child; }",
            &[(&child, false, true)],
        ),
        // A test-only invocation holds for everything in it.
        (
            "#[cfg(test)] items! { mod child; }",
            &[(&child, false, false)],
        ),
        // `#[path]` is from the file's directory, as it is outside of a macro.
        (
            r#"items! { #[path = "other.rs"] mod child; }"#,
            &[(&["src/other.rs"], true, true)],
        ),
        (
            r#"items! { #[cfg_attr(test, path = "t.rs")] mod child; }"#,
            &[(&["src/t.rs"], false, false), (&child, true, true)],
        ),
        // An inline module in the tokens gives its directory to what it declares.
        (
            "items! { mod outer { mod child; } }",
            &[(
                &["src/nested/outer/child.rs", "src/nested/outer/child/mod.rs"],
                true,
                true,
            )],
        ),
        (
            "items! { #[cfg(test)] mod outer { mod child; } mod unix; }",
            &[
                (
                    &["src/nested/outer/child.rs", "src/nested/outer/child/mod.rs"],
                    false,
                    false,
                ),
                (&unix, true, true),
            ],
        ),
        // An invocation inside an inline module, and one inside another.
        (
            "mod outer { items! { mod child; } }",
            &[(
                &["src/nested/outer/child.rs", "src/nested/outer/child/mod.rs"],
                true,
                true,
            )],
        ),
        ("outer! { inner! { mod child; } }", &[(&child, true, true)]),
        // An include beside a module, as before.
        (
            r#"items! { mod child; include!("extra.rs"); }"#,
            &[(&child, true, true), (&["src/extra.rs"], true, true)],
        ),
        // Not declarations: a name spliced in, a path, a field, and the rules of a macro
        // (resolved where the macro is used), also when defined inside an invocation.
        ("quote! { mod #name; }", &[]),
        ("call!(crate::r#mod::child, x.r#mod);", &[]),
        ("macro_rules! m { () => { mod child; } }", &[]),
        (
            "items! { macro_rules! m { () => { mod child; } } mod unix; }",
            &[(&unix, true, true)],
        ),
        // An attribute that is not of the declaration does not reach it.
        (
            "items! { #[cfg(test)] fn only() {} mod child; }",
            &[(&child, true, true)],
        ),
        (
            "items! { #[cfg(test)] const A: u8 = 1; mod child; }",
            &[(&child, true, true)],
        ),
    ];
    for (source, expected) in rows {
        let edges: Vec<(Vec<PathBuf>, bool, bool)> =
            external(source, Path::new("src/nested.rs"), Path::new("src/nested"))
                .into_iter()
                .map(|module| {
                    assert!(module.is_module, "{source}");
                    (module.paths, module.production, module.non_test)
                })
                .collect();
        let expected: Vec<(Vec<PathBuf>, bool, bool)> = expected
            .iter()
            .map(|(paths, production, non_test)| {
                (
                    paths.iter().map(PathBuf::from).collect(),
                    *production,
                    *non_test,
                )
            })
            .collect();
        assert_eq!(edges, expected, "{source}");
    }
}
