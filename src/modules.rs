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

fn scan_nested_includes_in_tokens(
    tokens: proc_macro2::TokenStream,
    file_dir: &Path,
    manifest_dir: Option<&Path>,
    active: bool,
    non_test_active: bool,
    out: &mut Vec<Module>,
    has_unresolvable_non_test_include: &mut bool,
) {
    use proc_macro2::TokenTree;
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    let mut i = 0;
    while i < trees.len() {
        if i + 2 < trees.len()
            && let TokenTree::Ident(ident) = &trees[i]
            && let TokenTree::Punct(bang) = &trees[i + 1]
            && bang.as_char() == '!'
            && let TokenTree::Group(group) = &trees[i + 2]
        {
            let name = ident.to_string();
            let preceded_by_colon = i >= 2
                && matches!(&trees[i - 1], TokenTree::Punct(p) if p.as_char() == ':')
                && matches!(&trees[i - 2], TokenTree::Punct(p) if p.as_char() == ':');
            if !preceded_by_colon
                && matches!(name.as_str(), "include" | "include_str" | "include_bytes")
            {
                let is_mod = name == "include";
                if let Some(file) = eval_include_tokens(group.stream(), file_dir, manifest_dir) {
                    let directory = file.parent().unwrap_or(file_dir).to_path_buf();
                    out.push(Module {
                        paths: vec![file],
                        directory,
                        production: is_mod && active,
                        non_test: non_test_active,
                        is_module: is_mod,
                    });
                } else if non_test_active {
                    *has_unresolvable_non_test_include = true;
                }
                i += 3;
                continue;
            }
        }
        if let TokenTree::Group(group) = &trees[i] {
            scan_nested_includes_in_tokens(
                group.stream(),
                file_dir,
                manifest_dir,
                active,
                non_test_active,
                out,
                has_unresolvable_non_test_include,
            );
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
        };
    }
    let Ok(parsed) = syn::parse_file(source) else {
        return ExternalScan {
            modules: vec![],
            has_unresolvable_non_test_include: false,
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
    }

    impl Modules<'_> {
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
            let mut alternatives = Vec::new();
            let mut default = true;
            let mut defaults_in_production = true;
            for attr in &node.attrs {
                default &= !attr.path().is_ident("path");
                defaults_in_production &=
                    !path_alternatives(&attr.meta, true, true, &mut alternatives);
            }
            if default {
                alternatives.push((None, defaults_in_production));
            }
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

                    let base = if named.is_some() && finder.inline.is_empty() {
                        finder.file_dir.to_path_buf()
                    } else {
                        let mut base = finder.directory.to_path_buf();
                        for part in &finder.inline {
                            base.push(part);
                        }
                        base
                    };
                    let (paths, directory) = if let Some(relative) = named {
                        let file = base.join(relative);
                        let directory = file.parent().unwrap_or(&base).to_path_buf();
                        (vec![file], directory)
                    } else {
                        let directory = base.join(&name);
                        (
                            vec![base.join(format!("{name}.rs")), directory.join("mod.rs")],
                            directory,
                        )
                    };
                    finder.result.push(Module {
                        paths,
                        directory,
                        production: finder.active && alt_non_test,
                        non_test: finder.non_test_active && alt_non_test,
                        is_module: true,
                    });
                }
            });
        }

        fn visit_macro(&mut self, node: &'ast syn::Macro) {
            if node.path.is_ident("include") {
                if let Some(file) = eval_include_arg(node, self.file_dir, self.manifest_dir) {
                    let directory = file.parent().unwrap_or(self.file_dir).to_path_buf();
                    self.result.push(Module {
                        paths: vec![file],
                        directory,
                        production: self.active,
                        non_test: self.non_test_active,
                        is_module: true,
                    });
                } else if self.non_test_active {
                    self.has_unresolvable_non_test_include = true;
                }
            } else if node.path.is_ident("include_str") || node.path.is_ident("include_bytes") {
                if let Some(file) = eval_include_arg(node, self.file_dir, self.manifest_dir) {
                    let directory = file.parent().unwrap_or(self.file_dir).to_path_buf();
                    self.result.push(Module {
                        paths: vec![file],
                        directory,
                        production: false,
                        non_test: self.non_test_active,
                        is_module: false,
                    });
                } else if self.non_test_active {
                    self.has_unresolvable_non_test_include = true;
                }
            } else if !node.path.is_ident("macro_rules") {
                scan_nested_includes_in_tokens(
                    node.tokens.clone(),
                    self.file_dir,
                    self.manifest_dir,
                    self.active,
                    self.non_test_active,
                    &mut self.result,
                    &mut self.has_unresolvable_non_test_include,
                );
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
    };
    modules.visit_file(&parsed);
    ExternalScan {
        modules: modules.result,
        has_unresolvable_non_test_include: modules.has_unresolvable_non_test_include,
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
}
