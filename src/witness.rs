//! Finds source mutations and candidate tests whose results can be compared by execution.

use std::collections::BTreeMap;
use std::ops::{Range, RangeInclusive};

use syn::spanned::Spanned;
use syn::{Expr, FnArg, Item, ItemFn, Pat, Type};

use crate::report::VerifiedWitness;

mod assertions;
mod common;
mod keys;
mod relations;
mod rounding;
mod sequences;
mod simple;

pub(crate) use assertions::unpinned_calls;

pub(crate) const TEST_NAME: &str = "__tmt_witness";
pub(crate) const OUTPUT_ENV: &str = "TMT_WITNESS_OUTPUT";

#[derive(Clone, Debug)]
pub(crate) struct Edit {
    pub span: Range<usize>,
    pub replacement: String,
}

#[derive(Debug)]
pub(crate) struct Candidate {
    pub edits: Vec<Edit>,
    pub scope: RangeInclusive<usize>,
    pub signature_lines: Vec<usize>,
    pub description: String,
    /// The name of the change (see `rules::RULES`), where the mutant is the candidate's own.
    pub rule: &'static str,
    pub existing: bool,
    /// What to do about a survivor that no scenario could show the effect of.
    pub advice: Option<String>,
    /// The file the candidate is of, in the working copy: set by who asked.
    pub file: std::path::PathBuf,
    pub scenarios: Vec<Scenario>,
    /// The finding the candidate is the mutant of, where that is not at its first edit. Such a candidate only looks for a stronger
    /// assertion: it has nothing to say about a finding that asks for an input.
    pub finding_at: Option<FindingPlace>,
}

#[derive(Clone, Debug)]
pub(crate) struct FindingPlace {
    pub line: usize,
    pub column: usize,
    /// See `report::Origin::site`: several findings can be at one place.
    pub site: String,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Scenario {
    pub setup: String,
    pub expression: String,
    pub assertion_prefix: String,
    pub guidance: Option<String>,
    pub fixture_expectation: Option<String>,
    pub placement: Option<Placement>,
    pub source_test: Option<String>,
    /// Where the expression is looked at in the middle of a test's own code: what the
    /// test does after it (`setup` is what it does before). The value is recorded where
    /// the test computes it and given on to the test.
    pub after: Option<String>,
    /// The line and column of the file at which the test has the expression, where
    /// `after` is set: a test may make the same call in several places.
    pub call_at: Option<(usize, usize)>,
    position: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Placement {
    pub offset: usize,
    pub module: String,
}

#[derive(Debug)]
pub(crate) struct Observation {
    pub value: String,
    pub equals_expected: Option<bool>,
}

impl Scenario {
    pub fn test_name(&self, name: &str) -> String {
        self.placement.as_ref().map_or_else(
            || name.to_owned(),
            |placement| format!("{}::{name}", placement.module),
        )
    }

    pub fn test_edit(&self, source: &str, name: &str, expected: Option<&str>) -> Edit {
        self.test_edit_with_field(source, name, None, expected)
    }

    pub fn test_edit_with_field(
        &self,
        source: &str,
        name: &str,
        field_path: Option<&str>,
        expected: Option<&str>,
    ) -> Edit {
        let offset = self.placement.as_ref().map_or(source.len(), |p| p.offset);
        Edit {
            span: offset..offset,
            replacement: self.test_source(name, field_path, expected),
        }
    }

    fn test_source(&self, name: &str, field_path: Option<&str>, expected: Option<&str>) -> String {
        let result_type = if self.position {
            ": __tmt_witness_std::option::Option<__tmt_witness_std::primitive::usize>"
        } else {
            ""
        };
        let subject = match field_path {
            Some(path) => format!("&result.{path}"),
            None => "&result".to_owned(),
        };
        let observation = match expected {
            Some(expected) => format!(
                r#"__tmt_witness_std::format!("{{result:?}}\t{{}}\n", {subject} == &({expected}))"#
            ),
            None => r#"__tmt_witness_std::format!("{result:?}\n")"#.to_owned(),
        };
        let record = format!(
            r#"let path = __tmt_witness_std::env::var_os("{OUTPUT_ENV}").unwrap();
    let mut output = __tmt_witness_std::fs::OpenOptions::new().append(true).open(path).unwrap();
    __tmt_witness_std::io::Write::write_all(&mut output, ({observation}).as_bytes()).unwrap();"#
        );
        let body = match &self.after {
            // The test as it is written, with the value recorded on its way.
            Some(after) => format!(
                "{setup}{{ let result{result_type} = {expression};\n    {{ {record} }}\n    result }}{after}",
                setup = self.setup,
                expression = self.expression,
            ),
            None => format!(
                "{setup}\n    let result{result_type} = {expression};\n    {record}",
                setup = self.setup,
                expression = self.expression,
            ),
        };
        format!(
            r#"
#[test]
fn {name}() {{
    extern crate std as __tmt_witness_std;
    {body}
}}
"#
        )
    }

    pub fn observation(&self, output: &str, compares: bool) -> Option<Observation> {
        let line = output.strip_suffix('\n')?;
        let (value, equals_expected) = if compares {
            let (value, compared) = line.rsplit_once('\t')?;
            (value, Some(compared.parse::<bool>().ok()?))
        } else {
            (line, None)
        };
        if value.is_empty() || value.chars().any(char::is_control) {
            return None;
        }
        if self.position {
            parse_observation(&format!("{value}\n"))?;
        }
        Some(Observation {
            value: value.to_owned(),
            equals_expected,
        })
    }

    pub fn verified(&self, original: String, mutant: String) -> Option<VerifiedWitness> {
        self.build_verified(original, mutant, None)
    }

    pub fn verified_field(
        &self,
        original: String,
        mutant: String,
        field_path: String,
        expected_field: String,
    ) -> Option<VerifiedWitness> {
        if !is_expected_literal(&expected_field) {
            return None;
        }
        self.build_verified(original, mutant, Some((field_path, expected_field)))
    }

    fn build_verified(
        &self,
        original: String,
        mutant: String,
        narrowed: Option<(String, String)>,
    ) -> Option<VerifiedWitness> {
        (original != mutant).then(|| {
            let call = self
                .expression
                .strip_prefix("self::")
                .unwrap_or(&self.expression);
            let (field, assert_stmt) = match narrowed {
                Some((field_path, field_orig)) => {
                    let target = format_field_target(call, &field_path);
                    (
                        Some(field_path),
                        format!("assert_eq!({target}, {field_orig});"),
                    )
                }
                None => (None, format!("assert_eq!({call}, {original});")),
            };
            let guidance = self
                .guidance
                .as_ref()
                .filter(|_| {
                    self.fixture_expectation
                        .as_ref()
                        .is_none_or(|expected| *expected == original)
                })
                .cloned();
            VerifiedWitness {
                call: call.to_owned(),
                assertion: if self.assertion_prefix.is_empty() {
                    assert_stmt
                } else {
                    format!("{} {assert_stmt}", self.assertion_prefix.trim_end())
                },
                field,
                original,
                mutant,
                guidance,
                individually_killed: None,
                in_test: self.after.as_ref().and(self.source_test.clone()),
                in_test_line: self.after.as_ref().and(self.call_at).map(|at| at.0),
                in_test_column: self.after.as_ref().and(self.call_at).map(|at| at.1),
            }
        })
    }
}

fn format_field_target(call: &str, field_path: &str) -> String {
    let postfix_safe = syn::parse_str::<Expr>(call).is_ok_and(|expr| {
        matches!(
            expr,
            Expr::Call(_)
                | Expr::MethodCall(_)
                | Expr::Path(_)
                | Expr::Field(_)
                | Expr::Index(_)
                | Expr::Paren(_)
                | Expr::Await(_)
                | Expr::Try(_)
        )
    });
    if postfix_safe {
        format!("{call}.{field_path}")
    } else {
        format!("({call}).{field_path}")
    }
}

/// Converts a `Debug` struct field name into a valid Rust field-access identifier segment.
/// Supports Unicode identifiers and Rust keywords printed without `r#` by `#[derive(Debug)]`
/// (e.g. `type` -> `r#type`).
fn rust_field_segment(text: &str) -> Option<String> {
    if text.is_empty() || text.chars().any(char::is_whitespace) {
        return None;
    }
    // `gen` is a reserved keyword in Rust 2024 that `syn` still parses as an identifier.
    if text == "gen" {
        return Some("r#gen".to_owned());
    }
    if syn::parse_str::<syn::Ident>(text).is_ok() {
        return Some(text.to_owned());
    }
    let raw = format!("r#{text}");
    if syn::parse_str::<syn::Ident>(&raw).is_ok() {
        return Some(raw);
    }
    None
}

fn is_debug_type_name(text: &str) -> bool {
    !text.is_empty()
        && !text.chars().any(char::is_whitespace)
        && (syn::parse_str::<syn::Ident>(text).is_ok()
            || syn::parse_str::<syn::Ident>(&format!("r#{text}")).is_ok())
}

/// Parses a Rust `Debug` named struct (`TypeName { f1: v1, f2: v2 }`) with at least two
/// distinct fields. Returns `None` for non-structs, single-field structs, non-exhaustive
/// `..` output, or malformed/crossed delimiters.
pub(crate) fn parse_debug_struct(text: &str) -> Option<(&str, Vec<(&str, &str)>)> {
    let trimmed = text.trim();
    let open = trimmed.find('{')?;
    if !trimmed.ends_with('}') {
        return None;
    }
    let name = trimmed[..open].trim();
    if !is_debug_type_name(name) {
        return None;
    }
    let inner = trimmed[open + 1..trimmed.len() - 1].trim();
    if inner.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    let mut delims: Vec<u8> = Vec::new();
    let mut in_string = false;
    let mut in_char = false;
    let mut escaped = false;
    let mut start = 0usize;
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if in_char {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'\'' {
                in_char = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'\'' => in_char = true,
            b'(' => delims.push(b')'),
            b'[' => delims.push(b']'),
            b'{' => delims.push(b'}'),
            b')' | b']' | b'}' => {
                if delims.pop() != Some(b) {
                    return None;
                }
            }
            b',' if delims.is_empty() => {
                parts.push(inner[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if in_string || in_char || !delims.is_empty() {
        return None;
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    if parts.len() < 2 {
        return None;
    }
    let mut fields = Vec::with_capacity(parts.len());
    let mut seen = std::collections::HashSet::with_capacity(parts.len());
    for part in parts {
        if part == ".." {
            return None;
        }
        let (key, value) = part.split_once(':')?;
        let key = key.trim();
        let value = value.trim();
        if key.is_empty()
            || key.chars().any(char::is_whitespace)
            || value.is_empty()
            || !seen.insert(key)
        {
            return None;
        }
        fields.push((key, value));
    }
    Some((name, fields))
}

/// When `original` and `mutant` are Debug-formatted named structs of the same type and field
/// set that differ on exactly one field (recursively), returns `(field_path, orig_val, mut_val)`
/// where each path segment is a valid Rust field identifier (using `r#...` for keywords).
pub(crate) fn narrow_struct_field(
    original: &str,
    mutant: &str,
) -> Option<(Vec<String>, String, String)> {
    let (orig_name, orig_fields) = parse_debug_struct(original)?;
    let (mut_name, mut_fields) = parse_debug_struct(mutant)?;
    if orig_name != mut_name || orig_fields.len() != mut_fields.len() {
        return None;
    }
    let mut_map: BTreeMap<&str, &str> = mut_fields.into_iter().collect();
    let mut differing: Option<(&str, &str, &str)> = None;
    for (key, orig_val) in orig_fields {
        let mut_val = *mut_map.get(key)?;
        if orig_val != mut_val {
            if differing.is_some() {
                return None;
            }
            differing = Some((key, orig_val, mut_val));
        }
    }
    let (key, orig_val, mut_val) = differing?;
    let segment = rust_field_segment(key)?;
    if let Some((mut deeper_path, deep_orig, deep_mut)) = narrow_struct_field(orig_val, mut_val) {
        let mut path = Vec::with_capacity(deeper_path.len() + 1);
        path.push(segment);
        path.append(&mut deeper_path);
        Some((path, deep_orig, deep_mut))
    } else {
        Some((vec![segment], orig_val.to_owned(), mut_val.to_owned()))
    }
}

/// Debug output may resemble code that has side effects. Only try literal expectations.
pub(crate) fn is_expected_literal(text: &str) -> bool {
    fn literal(expr: &Expr) -> bool {
        match expr {
            Expr::Lit(value) => !matches!(value.lit, syn::Lit::Verbatim(_)),
            Expr::Unary(value) if matches!(value.op, syn::UnOp::Neg(_)) => {
                matches!(value.expr.as_ref(), Expr::Lit(number) if matches!(number.lit, syn::Lit::Int(_) | syn::Lit::Float(_)))
            }
            Expr::Path(_) => path_ident(expr).is_some_and(|name| name == "None"),
            Expr::Array(array) => array.elems.iter().all(literal),
            Expr::Tuple(tuple) => tuple.elems.iter().all(literal),
            Expr::Call(call) => {
                path_ident(&call.func)
                    .is_some_and(|name| matches!(name.to_string().as_str(), "Some" | "Ok" | "Err"))
                    && call.args.len() == 1
                    && call.args.first().is_some_and(literal)
            }
            _ => false,
        }
    }
    syn::parse_str::<Expr>(text).is_ok_and(|expr| literal(&expr))
}

pub(crate) fn render_edits(
    source: &str,
    edits: &[Edit],
    insertion: Option<(usize, &str)>,
) -> Option<String> {
    let mut replacements: Vec<_> = edits
        .iter()
        .map(|edit| (edit.span.clone(), edit.replacement.as_str()))
        .collect();
    if let Some((offset, text)) = insertion {
        replacements.push((offset..offset, text));
    }
    replacements.sort_by_key(|(range, _)| (range.start, range.end));

    let mut capacity = source.len();
    let mut end = 0;
    for (range, replacement) in &replacements {
        source.get(end..range.start)?;
        // tmt:ignore the capacity is a hint: any number gives the same text
        capacity -= source.get(range.clone())?.len();
        // tmt:ignore the capacity is a hint: any number gives the same text
        capacity = capacity.checked_add(replacement.len())?;
        end = range.end;
    }

    let mut result = String::with_capacity(capacity);
    let mut end = 0;
    for (range, replacement) in replacements {
        result.push_str(&source[end..range.start]);
        result.push_str(replacement);
        end = range.end;
    }
    result.push_str(&source[end..]);
    Some(result)
}

#[derive(Debug)]
struct PositionSearch {
    pub method: Range<usize>,
    pub lines: RangeInclusive<usize>,
    pub signature_line: usize,
    pub call: String,
}

impl PositionSearch {
    fn scenario(&self) -> Scenario {
        Scenario {
            expression: format!("self::{}", self.call),
            position: true,
            ..Default::default()
        }
    }
}

pub(crate) fn discover_parsed(
    source: &str,
    file: &syn::File,
    include_existing: bool,
) -> Vec<Candidate> {
    if crate::instrument::is_test_only(&file.attrs) || crate::instrument::is_skipped(&file.attrs) {
        return vec![];
    }
    let mut candidates = position_searches(source, file)
        .into_iter()
        .map(|search| {
            let scenario = search.scenario();
            Candidate {
                edits: vec![Edit {
                    span: search.method,
                    replacement: "rposition".to_owned(),
                }],
                scope: search.lines,
                signature_lines: vec![search.signature_line],
                description: "replace `position` with `rposition`".to_owned(),
                rule: "position-swap",
                existing: false,
                advice: None,
                file: Default::default(),
                finding_at: None,
                scenarios: vec![scenario],
            }
        })
        .collect();
    simple::discover(source, file, &mut candidates, include_existing);
    relations::discover(source, file, &mut candidates);
    rounding::discover(source, file, &mut candidates);
    keys::discover(source, file, &mut candidates);
    sequences::discover(source, file, &mut candidates, include_existing);
    candidates
}

fn position_searches(source: &str, file: &syn::File) -> Vec<PositionSearch> {
    let mut seeds = None;
    file.items
        .iter()
        .filter_map(|item| {
            let Item::Fn(function) = item else {
                return None;
            };
            let search = position_method(function)?;
            let span = search.method.span();
            let expression = search.span();
            let range = span.byte_range();
            if source.get(range.clone()) != Some("position") {
                return None;
            }
            let function_name = &function.sig.ident;
            let needle = seeds
                .get_or_insert_with(|| search_values(file))
                .get(&function_name.to_string())
                .copied()
                .unwrap_or(0);
            Some(PositionSearch {
                method: range,
                lines: expression.start().line..=expression.end().line,
                signature_line: function.sig.span().start().line,
                call: format!("{function_name}(&[{needle}, {needle}], {needle})"),
            })
        })
        .collect()
}

fn binding(pattern: &Pat) -> Option<&syn::Ident> {
    common::immutable_binding(pattern)
}

fn path_ident(expr: &Expr) -> Option<&syn::Ident> {
    common::path_ident(expr)
}

fn position_method(function: &ItemFn) -> Option<&syn::ExprMethodCall> {
    if !common::is_plain_fn(function, common::Allow::NOTHING) {
        return None;
    }
    let signature = &function.sig;
    let [FnArg::Typed(values), FnArg::Typed(needle)] =
        signature.inputs.iter().collect::<Vec<_>>()[..]
    else {
        return None;
    };
    let Type::Reference(reference) = values.ty.as_ref() else {
        return None;
    };
    let Type::Slice(slice) = reference.elem.as_ref() else {
        return None;
    };
    let (Type::Path(element), Type::Path(needle_type)) = (slice.elem.as_ref(), needle.ty.as_ref())
    else {
        return None;
    };
    let integer = element.path.get_ident()?;
    // tmt:ignore the two `qself` checks are defensive: a parsed qualified path is never a lone identifier, so `get_ident` has refused it already
    if reference.mutability.is_some()
        || element.qself.is_some()
        || needle_type.qself.is_some()
        || needle_type.path.get_ident() != Some(integer)
        || !matches!(
            integer.to_string().as_str(),
            "u8" | "u16"
                | "u32"
                | "u64"
                | "u128"
                | "usize"
                | "i8"
                | "i16"
                | "i32"
                | "i64"
                | "i128"
                | "isize"
        )
    {
        return None;
    }
    let [syn::Stmt::Expr(Expr::MethodCall(search), None)] = &function.block.stmts[..] else {
        return None;
    };
    let Expr::MethodCall(iter) = search.receiver.as_ref() else {
        return None;
    };
    let Expr::Closure(predicate) = search.args.first()? else {
        return None;
    };
    if search.method != "position"
        || search.args.len() != 1
        || search.turbofish.is_some()
        || iter.method != "iter"
        || !iter.args.is_empty()
        || iter.turbofish.is_some()
        || path_ident(&iter.receiver) != Some(binding(&values.pat)?)
        || predicate.inputs.len() != 1
    {
        return None;
    }
    let value = binding(predicate.inputs.first()?)?;
    let needle = binding(&needle.pat)?;
    let Expr::Binary(equal) = predicate.body.as_ref() else {
        return None;
    };
    let matches_operands = |lhs: &Expr, rhs: &Expr| {
        matches!(lhs, Expr::Unary(deref) if matches!(deref.op, syn::UnOp::Deref(_))
            && path_ident(&deref.expr) == Some(value))
            && path_ident(rhs) == Some(needle)
    };
    (matches!(equal.op, syn::BinOp::Eq(_))
        && (matches_operands(&equal.left, &equal.right)
            || matches_operands(&equal.right, &equal.left)))
    .then_some(search)
}

/// The value each function of the file is first called with by the tests as the second of
/// two arguments, where that is an integer literal every supported integer type can hold.
fn search_values(file: &syn::File) -> BTreeMap<String, u8> {
    common::test_calls(file)
        .into_iter()
        .filter_map(|(name, calls)| {
            let value = calls.iter().find_map(|args| match &args[..] {
                [_, value] => common::unsigned_literal(value).filter(|value| *value <= 127),
                _ => None,
            })?;
            Some((name, value as u8))
        })
        .collect()
}

/// Exactly one complete line, produced by one successful invocation of the test.
pub(crate) fn parse_observation(output: &str) -> Option<String> {
    let line = output.strip_suffix('\n')?;
    if line != "None" {
        let index = line.strip_prefix("Some(")?.strip_suffix(')')?;
        if index.parse::<usize>().ok()?.to_string() != index {
            return None;
        }
    }
    Some(line.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quote::ToTokens;

    #[test]
    fn test_only_library_does_not_propose_source_witnesses() {
        let discover =
            |source: &str| discover_parsed(source, &syn::parse_file(source).unwrap(), true);
        let code = "pub fn chars(text: &str) -> usize { text.chars().count() }";
        assert!(!discover(code).is_empty());
        assert!(discover(&format!("#![cfg(test)]\n{code}")).is_empty());
        assert!(discover(&format!("#![mutants::skip]\n{code}")).is_empty());
    }

    #[test]
    fn witness_test_edits_keep_names_and_placement_for_each_input() {
        // Full 3-way table from witness.pict.
        for nested in [false, true] {
            for expected in [None, Some("7")] {
                for count in [1, 2] {
                    let source = "mod tests { fn helper() {} }";
                    let scenario = Scenario {
                        expression: "7".into(),
                        placement: nested.then(|| Placement {
                            module: "tests".into(),
                            offset: source.len() - 1,
                        }),
                        ..Scenario::default()
                    };
                    let edits: Vec<_> = (0..count)
                        .map(|index| scenario.test_edit(source, &format!("case_{index}"), expected))
                        .collect();
                    let rendered = render_edits(source, &edits, None).unwrap();
                    let parsed = syn::parse_file(&rendered).unwrap();
                    let syn::Item::Mod(module) = &parsed.items[0] else {
                        panic!("{rendered}");
                    };
                    let functions = if nested {
                        &module.content.as_ref().unwrap().1[1..]
                    } else {
                        &parsed.items[1..]
                    };
                    assert_eq!(functions.len(), count);
                    for (index, item) in functions.iter().enumerate() {
                        let syn::Item::Fn(item) = item else {
                            panic!("{rendered}");
                        };
                        let name = format!("case_{index}");
                        assert_eq!(item.sig.ident, name);
                        let expected_name = if nested {
                            format!("tests::{name}")
                        } else {
                            name.clone()
                        };
                        assert_eq!(scenario.test_name(&name), expected_name);
                        assert_eq!(
                            item.block.to_token_stream().to_string().contains("=="),
                            expected.is_some()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn witness_edits_compose_and_keep_insertion_offsets_in_the_original_source() {
        let source = "éxy";
        let first = Edit {
            span: 2..3,
            replacement: "first".into(),
        };
        let second = Edit {
            span: 3..4,
            replacement: "last".into(),
        };
        assert_eq!(
            render_edits(source, &[second, first], Some((4, "!"))).as_deref(),
            Some("éfirstlast!")
        );
        let bad = Edit {
            span: 1..3,
            replacement: "wrong".into(),
        };
        assert_eq!(render_edits(source, &[bad], None), None);
        let mut reversed = Edit {
            span: 2..3,
            replacement: "wrong".into(),
        };
        reversed.span.end = 0;
        assert_eq!(render_edits(source, &[reversed], None), None);
        assert_eq!(
            render_edits(source, &[], Some((2, "!"))).as_deref(),
            Some("é!xy")
        );
        let overlapping = [
            Edit {
                span: 0..3,
                replacement: "one".into(),
            },
            Edit {
                span: 2..4,
                replacement: "two".into(),
            },
        ];
        assert_eq!(render_edits(source, &overlapping, None), None);
    }

    #[test]
    fn witness_expected_values_are_literals_and_equality_output_is_explicit() {
        for valid in [
            "None",
            "Some(\"old\")",
            "Ok(-3)",
            "Err(\"why\")",
            "[2, 1]",
            "false",
            "-3",
            "(2, true)",
        ] {
            assert!(is_expected_literal(valid), "{valid}");
        }
        for invalid in [
            "Missing",
            "Some(fetch())",
            "Some(1, 2)",
            "None(1)",
            "-true",
            "!1",
            "[file.remove()]",
            "counter.next()",
            "{ 1 }",
            "!true",
        ] {
            assert!(!is_expected_literal(invalid), "{invalid}");
        }
        let scenario = Scenario::default();
        let observation = scenario.observation("Some(2)\tfalse\n", true).unwrap();
        assert_eq!(observation.value, "Some(2)");
        assert_eq!(observation.equals_expected, Some(false));
        let observed_only = scenario.observation("2\n", false).unwrap();
        assert_eq!(observed_only.value, "2");
        assert_eq!(observed_only.equals_expected, None);
        assert!(scenario.observation("\n", false).is_none());
        for corrupted in ["2\n", "2\tunknown\n", "2\n2\ttrue\n", "2\ttrue"] {
            assert!(
                scenario.observation(corrupted, true).is_none(),
                "{corrupted:?}"
            );
        }
    }

    #[test]
    fn position_searches_require_an_integer_slice_and_direct_equality() {
        let source = r#"
            /// Índice
            fn search(xs: &[u16], key: u16) -> Option<usize> { xs.iter().position(|x| *x == key) }
            #[inline]
            #[must_use]
            fn reverse(xs: &[i8], key: i8) -> Option<usize> { xs.iter().position(|x| key == *x) }
            fn nested(xs: &[i8], key: i8) -> Option<usize> { xs.iter().position(|x| *x == key) }
            fn other_type(xs: &[u8], key: u16) -> Option<usize> { xs.iter().position(|x| *x == key) }
            fn other_slice(xs: &[u8], key: u8) -> Option<usize> { other.iter().position(|x| *x == key) }
            fn not_equal(xs: &[u8], key: u8) -> Option<usize> { xs.iter().position(|x| *x != key) }
            fn condition(xs: &[u8], key: u8) -> Option<usize> { xs.iter().position(|x| *x == key && f()) }
            fn shadow(xs: &[i8], key: i8) -> Option<usize> { xs.iter().position(|x| x == x) }
            #[cfg(test)]
            fn test_helper(xs: &[u8], key: u8) -> Option<usize> { xs.iter().position(|x| *x == key) }
            #[test]
            fn hits() {
                assert_eq!(search(&[2, 9], 9), Some(1));
                assert_eq!(search(&[2], 4), None);
                assert_eq!(reverse(&[1], 255), None);
                assert_ne!(Some(nested(&[11], 11)), None);
            }
        "#;
        let searches = position_searches(source, &syn::parse_file(source).unwrap());
        assert_eq!(searches.len(), 3, "{searches:?}");
        assert_eq!(searches[0].call, "search(&[9, 9], 9)");
        assert_eq!(searches[1].call, "reverse(&[0, 0], 0)");
        assert_eq!(searches[2].call, "nested(&[11, 11], 11)");
        assert_eq!(&source[searches[0].method.clone()], "position");
        assert_eq!(searches[0].lines, 3..=3);
        assert_eq!(searches[0].signature_line, 3);
    }

    /// The value searched for is one a test asks for: a call in a test, by the name of the
    /// function or through `super::` / `crate::`, and in any assertion macro.
    #[test]
    fn position_seeds_come_from_calls_in_the_tests_only() {
        let needle = |extra: &str| {
            let source = format!(
                "fn search(xs: &[u8], key: u8) -> Option<usize> {{ xs.iter().position(|x| *x == key) }}\n{extra}"
            );
            let searches = position_searches(&source, &syn::parse_file(&source).unwrap());
            assert_eq!(searches.len(), 1, "{extra}");
            searches[0].call.clone()
        };
        for in_test in [
            "#[test] fn t() { search(&[1], 7); }",
            "#[test] fn t() { assert_eq!(search(&[1], 7), None); }",
            "#[test] fn t() { debug_assert_eq!(search(&[1], 7), None); }",
            "#[test] fn t() { debug_assert!(search(&[1], 7).is_none()); }",
            "#[test] fn t() { assert!(search(&[1], (7)).is_none()); }",
            "mod tests { #[test] fn t() { super::search(&[1], 7); } }",
            "#[test] fn t() { crate::search(&[1], 7); }",
        ] {
            assert_eq!(needle(in_test), "search(&[7, 7], 7)", "{in_test}");
        }
        for outside in [
            "struct S; impl S { fn m(&self) -> Option<usize> { search(&[1], 7) } }",
            "const C: Option<usize> = search(&[1], 7);",
            "static S: Option<usize> = search(&[1], 7);",
            "fn user() -> Option<usize> { search(&[1], 7) }",
            "#[test] fn t() { other::search(&[1], 7); }",
            "#[test] fn t() { Finder::search(&[1], 7); }",
            "#[test] fn t() { search(&[1], 200); }",
        ] {
            assert_eq!(needle(outside), "search(&[0, 0], 0)", "{outside}");
        }
    }

    #[test]
    fn position_observations_require_one_complete_value_and_a_difference() {
        for invalid in [
            "",
            "Some(0)",
            "Some(01)\n",
            "Some(0)\nSome(1)\n",
            "None\n\n",
            "panic\n",
        ] {
            assert_eq!(parse_observation(invalid), None, "{invalid:?}");
        }
        assert_eq!(parse_observation("None\n").as_deref(), Some("None"));
        let first = parse_observation("Some(0)\n").unwrap();
        let last = parse_observation("Some(1)\n").unwrap();
        let search = PositionSearch {
            method: 0..0,
            lines: 1..=1,
            signature_line: 1,
            call: "f(&[0, 0], 0)".into(),
        };
        assert_eq!(
            search.scenario().verified(first.clone(), first.clone()),
            None
        );
        let witness = search.scenario().verified(first, last).unwrap();
        assert_eq!(witness.original, "Some(0)");
        assert_eq!(witness.mutant, "Some(1)");
        assert_eq!(witness.assertion, "assert_eq!(f(&[0, 0], 0), Some(0));");
    }

    #[test]
    fn every_rule_family_contributes_candidates_for_one_file() {
        let source = r#"
            pub fn find(xs: &[u8], key: u8) -> Option<usize> { xs.iter().position(|x| *x == key) }
            pub fn chars(text: &str) -> usize { text.chars().count() }
            pub fn expiry(created: u64, updated: u64, expires: u64) -> bool { created < expires }
            pub fn encode(word: u16) -> [u8; 2] { word.to_le_bytes() }
            pub fn decode(bytes: [u8; 2]) -> u16 { u16::from_le_bytes(bytes) }
            #[cfg(test)]
            mod tests {
                use super::*;
                #[test]
                fn round_trip() {
                    let word = 0x1234;
                    assert_eq!(word, decode(encode(word)));
                }
            }
        "#;
        let found = discover_parsed(source, &syn::parse_file(source).unwrap(), true);
        let has = |description: &str| found.iter().any(|entry| entry.description == description);
        assert!(has("replace `position` with `rposition`"), "{found:?}");
        assert!(
            has("replace `text.chars().count()` with `text.len()`"),
            "{found:?}"
        );
        assert!(has("replace `created` with `updated`"), "{found:?}");
        let round_trip = found
            .iter()
            .find(|entry| entry.edits.len() == 2)
            .unwrap_or_else(|| panic!("{found:?}"));
        assert_eq!(round_trip.edits[0].replacement, "to_be_bytes");
        assert_eq!(round_trip.edits[1].replacement, "from_be_bytes");
    }

    #[test]
    fn a_position_scenario_declares_and_requires_an_optional_index() {
        let search = PositionSearch {
            method: 0..0,
            lines: 1..=1,
            signature_line: 1,
            call: "f(&[0, 0], 0)".into(),
        };
        let scenario = search.scenario();
        assert_eq!(scenario.expression, "self::f(&[0, 0], 0)");
        let test = scenario.test_edit("", "case", None).replacement;
        assert!(
            test.contains(
                "let result: __tmt_witness_std::option::Option<__tmt_witness_std::primitive::usize> = self::f(&[0, 0], 0);"
            ),
            "{test}"
        );
        assert_eq!(
            scenario.observation("Some(1)\n", false).unwrap().value,
            "Some(1)"
        );
        // Another scenario takes any printed value; a position has to be an index or `None`.
        for invalid in ["Some(01)\n", "7\n", "panic\n"] {
            assert!(
                scenario.observation(invalid, false).is_none(),
                "{invalid:?}"
            );
            assert!(
                Scenario::default().observation(invalid, false).is_some(),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn only_the_text_position_in_the_given_source_is_replaced() {
        let source = "fn f(xs: &[u8], x: u8) -> Option<usize> { xs.iter().position(|v| *v == x) }";
        let parsed = syn::parse_file(source).unwrap();
        assert_eq!(position_searches(source, &parsed).len(), 1);
        // The edit is a byte range of the source: text that does not hold the method there must stay as it is.
        let other = source.replace("position", "pos1tion");
        assert!(position_searches(&other, &parsed).is_empty());
    }

    #[test]
    fn the_search_method_itself_has_to_be_position() {
        let method = |source: &str| {
            let function: ItemFn = syn::parse_str(source).unwrap();
            position_method(&function).map(|search| search.method.to_string())
        };
        assert_eq!(
            method("fn f(xs: &[u8], x: u8) -> Option<usize> { xs.iter().position(|v| *v == x) }")
                .as_deref(),
            Some("position")
        );
        assert_eq!(
            method("fn f(xs: &[u8], x: u8) -> Option<usize> { xs.iter().rposition(|v| *v == x) }"),
            None
        );
    }

    #[test]
    fn syn_qualified_paths_are_never_a_lone_identifier() {
        // `position_method` and the rules below rely on this to refuse `<T>::u8` and `<T as A>::u8`.
        for qualified in ["<T>::u8", "<T as A>::u8"] {
            let Type::Path(path) = syn::parse_str::<Type>(qualified).unwrap() else {
                panic!("{qualified}");
            };
            assert!(path.qself.is_some(), "{qualified}");
            assert!(path.path.get_ident().is_none(), "{qualified}");
        }
    }

    #[test]
    fn position_search_discovery_rejects_unsupported_syntax() {
        for (prefix, params, body) in [
            (
                "fn f",
                "xs: &[u8], x: u8",
                "xs.iter().rposition(|v| *v == x)",
            ),
            (
                "fn f",
                "xs: &[u8], x: u8",
                "xs.iter().position(|v| *v == x, x)",
            ),
            (
                "fn f",
                "xs: &[u8], x: u8",
                "xs.iter().position::<_>(|v| *v == x)",
            ),
            (
                "fn f",
                "xs: &[u8], x: u8",
                "xs.iter_mut().position(|v| *v == x)",
            ),
            (
                "fn f",
                "xs: &[u8], x: u8",
                "xs.iter::<_>().position(|v| *v == x)",
            ),
            (
                "fn f",
                "xs: &[u8], x: u8",
                "xs.iter(x).position(|v| *v == x)",
            ),
            (
                "fn f",
                "xs: &[u8], x: u8",
                "xs.iter().position(|v, _| *v == x)",
            ),
            (
                "fn f",
                "xs: &[u8], x: u8",
                "xs.iter().position(|v| *v == other)",
            ),
            ("fn f", "xs: &[u8], x: u8", "xs.iter().position(|v| v == x)"),
            (
                "fn f",
                "xs: &mut [u8], x: u8",
                "xs.iter().position(|v| *v == x)",
            ),
            (
                "fn f",
                "xs: &[f32], x: f32",
                "xs.iter().position(|v| *v == x)",
            ),
            (
                "fn f",
                "xs: &[<T>::u8], x: u8",
                "xs.iter().position(|v| *v == x)",
            ),
            (
                "fn f",
                "xs: &[u8], x: <T>::u8",
                "xs.iter().position(|v| *v == x)",
            ),
            (
                "fn f",
                "ref xs: &[u8], x: u8",
                "xs.iter().position(|v| *v == x)",
            ),
            (
                "fn f",
                "xs: &[u8], mut x: u8",
                "xs.iter().position(|v| *v == x)",
            ),
            (
                "fn f",
                "xs: &[u8], x @ _: u8",
                "xs.iter().position(|v| *v == x)",
            ),
            (
                "async fn f",
                "xs: &[u8], x: u8",
                "xs.iter().position(|v| *v == x)",
            ),
            (
                "unsafe fn f",
                "xs: &[u8], x: u8",
                "xs.iter().position(|v| *v == x)",
            ),
            (
                "const fn f",
                "xs: &[u8], x: u8",
                "xs.iter().position(|v| *v == x)",
            ),
            (
                "extern \"Rust\" fn f",
                "xs: &[u8], x: u8",
                "xs.iter().position(|v| *v == x)",
            ),
            (
                "fn f<T>",
                "xs: &[u8], x: u8",
                "xs.iter().position(|v| *v == x)",
            ),
        ] {
            let source = format!("{prefix}({params}) -> Option<usize> {{ {body} }}");
            let parsed = syn::parse_file(&source).unwrap_or_else(|err| panic!("{source}: {err}"));
            assert!(position_searches(&source, &parsed).is_empty(), "{source}");
        }
    }

    #[test]
    fn narrow_struct_field_handles_flat_nested_strings_and_rejects_ambiguous_shapes() {
        // Flat struct differing on one field.
        assert_eq!(
            narrow_struct_field(
                "Quote { subtotal: 200, fee: 600 }",
                "Quote { subtotal: 200, fee: 203 }"
            ),
            Some((vec!["fee".into()], "600".into(), "203".into()))
        );

        // Nested struct narrowing recursively.
        assert_eq!(
            narrow_struct_field(
                "Resp { ok: true, meta: Meta { code: 200, msg: \"a, {b}\" } }",
                "Resp { ok: true, meta: Meta { code: 200, msg: \"err\" } }"
            ),
            Some((
                vec!["meta".into(), "msg".into()],
                "\"a, {b}\"".into(),
                "\"err\"".into()
            ))
        );

        // Escaped quotes inside string fields do not confuse delimiter splitting.
        assert_eq!(
            narrow_struct_field(
                r#"Row { a: "x\", y: 1", b: 10 }"#,
                r#"Row { a: "x\", y: 1", b: 20 }"#
            ),
            Some((vec!["b".into()], "10".into(), "20".into()))
        );

        // Reject multiple differing fields, different struct names, single-field structs, and `..`.
        assert_eq!(
            narrow_struct_field(
                "Quote { subtotal: 200, fee: 600 }",
                "Quote { subtotal: 100, fee: 203 }"
            ),
            None
        );
        assert_eq!(
            narrow_struct_field("A { x: 1, y: 2 }", "B { x: 1, y: 3 }"),
            None
        );
        assert_eq!(narrow_struct_field("Wrap { x: 1 }", "Wrap { x: 2 }"), None);
        assert_eq!(
            narrow_struct_field("Quote { subtotal: 200, .. }", "Quote { subtotal: 100, .. }"),
            None
        );

        // Raw keyword fields (`r#type` printed as `type`), Unicode identifiers, and crossed delimiters.
        assert_eq!(
            narrow_struct_field(
                "Event { type: 1, label: \"ok\" }",
                "Event { type: 2, label: \"ok\" }"
            ),
            Some((vec!["r#type".into()], "1".into(), "2".into()))
        );
        assert_eq!(
            narrow_struct_field(
                "Event { gen: 1, label: \"ok\" }",
                "Event { gen: 2, label: \"ok\" }"
            ),
            Some((vec!["r#gen".into()], "1".into(), "2".into()))
        );
        assert_eq!(
            narrow_struct_field("Event { type: 1, 値: 10 }", "Event { type: 1, 値: 20 }"),
            Some((vec!["値".into()], "10".into(), "20".into()))
        );
        assert_eq!(
            narrow_struct_field("Bad { a: ([)], b: 1 }", "Bad { a: ([)], b: 2 }"),
            None
        );

        // `Scenario::verified_field` emits the exact verified field assertion.
        let scenario = Scenario {
            expression: "quote(200, 3)".into(),
            ..Scenario::default()
        };
        let witness = scenario
            .verified_field(
                "Quote { subtotal: 200, fee: 600 }".into(),
                "Quote { subtotal: 200, fee: 203 }".into(),
                "fee".into(),
                "600".into(),
            )
            .unwrap();
        assert_eq!(witness.field.as_deref(), Some("fee"));
        assert_eq!(witness.assertion, "assert_eq!(quote(200, 3).fee, 600);");

        // Non-postfix call expressions are parenthesized before `.field`.
        let binary_scenario = Scenario {
            expression: "&quote(200, 3)".into(),
            ..Scenario::default()
        };
        let witness = binary_scenario
            .verified_field(
                "Quote { subtotal: 200, fee: 600 }".into(),
                "Quote { subtotal: 200, fee: 203 }".into(),
                "fee".into(),
                "600".into(),
            )
            .unwrap();
        assert_eq!(witness.assertion, "assert_eq!((&quote(200, 3)).fee, 600);");
    }
}
