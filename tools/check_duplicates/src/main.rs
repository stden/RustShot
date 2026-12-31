//! Detect exact clones of complete Rust statements, with a five-code-line minimum.
//!
//! Comments, punctuation-only lines, item signatures and partial argument lists
//! are not executable blocks. Statement sequences never cross block/item
//! boundaries. Test code and every cfg branch are parsed without exclusions.
//!
//! Usage: cargo run --manifest-path tools/check_duplicates/Cargo.toml -- src
//! Exit codes: 0 = clean, 1 = duplicates, 2 = invalid input or scan failure.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::{env, fs, io, process};

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::ToTokens;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};

/// Keep the original five-line threshold, counting lines containing code tokens.
const MIN_LINES: usize = 5;
const SKIP_DIRS: &[&str] = &["target", ".git"];

struct Statement {
    key: String,
    lines: Vec<usize>,
    start: usize,
    end: usize,
}

struct Block {
    path: PathBuf,
    statements: Vec<Statement>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Location {
    path: PathBuf,
    start: usize,
    end: usize,
}

#[derive(Clone, Copy)]
struct Seed {
    block: usize,
    start: usize,
    end: usize,
}

struct Duplicate {
    locations: Vec<Location>,
    code: Vec<String>,
}

struct Collector<'a> {
    path: &'a Path,
    blocks: &'a mut Vec<Block>,
}

impl Collector<'_> {
    fn macro_blocks(&mut self, tokens: TokenStream) {
        for token in tokens {
            if let TokenTree::Group(group) = token {
                if group.delimiter() == Delimiter::Brace {
                    let stream = TokenStream::from(TokenTree::Group(group.clone()));
                    if let Ok(block) = syn::parse2::<syn::Block>(stream) {
                        self.visit_block(&block);
                        continue;
                    }
                }
                self.macro_blocks(group.stream());
            }
        }
    }

    fn push(&mut self, statements: &mut Vec<Statement>) {
        if !statements.is_empty() {
            self.blocks.push(Block {
                path: self.path.to_owned(),
                statements: std::mem::take(statements),
            });
        }
    }
}

impl<'ast> Visit<'ast> for Collector<'_> {
    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        // Macro DSLs may contain ordinary Rust bodies (for example proptest).
        // Recover those blocks without evaluating cfgs or expanding macros.
        self.macro_blocks(node.tokens.clone());
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        let mut statements = Vec::new();
        for statement in &block.stmts {
            if matches!(statement, syn::Stmt::Item(_)) {
                // A nested item is a boundary, not part of its parent's logic.
                self.push(&mut statements);
                continue;
            }
            let tokens = statement.to_token_stream();
            let mut lines = Vec::new();
            let expression = match statement {
                syn::Stmt::Expr(expression, _) => Some(expression),
                syn::Stmt::Local(local) => local.init.as_ref().map(|init| &*init.expr),
                _ => None,
            };
            if expression.is_some_and(is_simple_call) {
                // Reusing a helper is the goal of deduplication. Wrapped
                // arguments must not turn one invocation into five code lines.
                lines.push(statement.span().start().line);
            } else {
                code_lines(tokens.clone(), &mut lines);
            }
            statements.push(Statement {
                key: tokens.to_string(),
                lines,
                start: statement.span().start().line,
                end: statement.span().end().line,
            });
        }
        self.push(&mut statements);
        visit::visit_block(self, block);
    }
}

fn is_simple_call(expression: &syn::Expr) -> bool {
    matches!(expression, syn::Expr::Call(call) if call.args.iter().all(is_simple_argument))
}

fn is_simple_argument(expression: &syn::Expr) -> bool {
    match expression {
        syn::Expr::Path(_) | syn::Expr::Lit(_) => true,
        syn::Expr::Field(field) => is_simple_argument(&field.base),
        syn::Expr::Reference(reference) => is_simple_argument(&reference.expr),
        syn::Expr::Paren(paren) => is_simple_argument(&paren.expr),
        syn::Expr::Unary(unary) => is_simple_argument(&unary.expr),
        syn::Expr::Tuple(tuple) => tuple.elems.iter().all(is_simple_argument),
        _ => false,
    }
}

/// Collect distinct identifier/literal-bearing lines up to the seed threshold.
/// Any statement reaching the threshold completes every window containing it.
fn code_lines(tokens: TokenStream, lines: &mut Vec<usize>) {
    let mut tokens = tokens.into_iter().peekable();
    while let Some(token) = tokens.next() {
        match token {
            TokenTree::Punct(ref punct) if punct.as_char() == '#' => {
                if matches!(tokens.peek(), Some(TokenTree::Punct(p)) if p.as_char() == '!') {
                    tokens.next();
                }
                if matches!(tokens.peek(), Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Bracket)
                {
                    tokens.next();
                }
            }
            TokenTree::Ident(_) | TokenTree::Literal(_) => {
                let line = token.span().start().line;
                if !lines.contains(&line) {
                    lines.push(line);
                }
            }
            TokenTree::Group(group) => code_lines(group.stream(), lines),
            TokenTree::Punct(_) => {}
        }
        if lines.len() == MIN_LINES {
            break;
        }
    }
}

fn collect_rs_files(dir: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    let mut entries = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_unstable_by_key(|entry| entry.path());
    for entry in entries {
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            if !SKIP_DIRS.iter().any(|name| entry.file_name() == *name) {
                collect_rs_files(&path, files)?;
            }
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
    Ok(())
}

fn load_blocks(dir: &Path) -> Result<Vec<Block>, String> {
    let mut files = Vec::new();
    collect_rs_files(dir, &mut files).map_err(|error| format!("{}: {error}", dir.display()))?;
    if files.is_empty() {
        return Err(format!("{}: no Rust source files found", dir.display()));
    }
    let mut blocks = Vec::new();
    for path in files {
        let source =
            fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        let syntax =
            syn::parse_file(&source).map_err(|error| format!("{}: {error}", path.display()))?;
        Collector {
            path: &path,
            blocks: &mut blocks,
        }
        .visit_file(&syntax);
    }
    Ok(blocks)
}

fn location(blocks: &[Block], seed: Seed) -> Location {
    let block = &blocks[seed.block];
    Location {
        path: block.path.clone(),
        start: block.statements[seed.start].start,
        end: block.statements[seed.end - 1].end,
    }
}

/// Both slices are sorted by path, start and end. Keep a covering interval
/// until it stops covering. Any earlier interval we skipped on that path
/// ended sooner and cannot help with a later start.
fn locations_contain(mut outer: &[Location], inner: &[Location]) -> bool {
    for location in inner {
        loop {
            let Some((candidate, rest)) = outer.split_first() else {
                return false;
            };
            if candidate.path == location.path
                && candidate.start <= location.start
                && candidate.end >= location.end
            {
                break;
            }
            outer = rest;
        }
    }
    true
}

fn find_duplicates(blocks: &[Block]) -> Vec<Duplicate> {
    let mut ids_by_key: HashMap<&str, u32> = HashMap::new();
    let mut block_ids: Vec<Vec<u32>> = Vec::with_capacity(blocks.len());
    for block in blocks {
        let mut ids = Vec::with_capacity(block.statements.len());
        for statement in &block.statements {
            let next_id = ids_by_key.len() as u32;
            let id = *ids_by_key.entry(statement.key.as_str()).or_insert(next_id);
            ids.push(id);
        }
        block_ids.push(ids);
    }

    let mut seen: HashMap<Vec<u32>, Vec<Seed>> = HashMap::new();
    let mut lines: Vec<usize> = Vec::with_capacity(MIN_LINES);
    let mut key_buf: Vec<u32> = Vec::with_capacity(MIN_LINES);
    for (block_index, block) in blocks.iter().enumerate() {
        let ids = &block_ids[block_index];
        for start in 0..block.statements.len() {
            lines.clear();
            key_buf.clear();
            for (offset, (statement, &id)) in block.statements[start..]
                .iter()
                .zip(ids[start..].iter())
                .enumerate()
            {
                for &line in &statement.lines {
                    if !lines.contains(&line) {
                        lines.push(line);
                        if lines.len() == MIN_LINES {
                            break;
                        }
                    }
                }
                key_buf.push(id);
                if lines.len() >= MIN_LINES {
                    let seed = Seed {
                        block: block_index,
                        start,
                        end: start + offset + 1,
                    };
                    if let Some(seeds) = seen.get_mut(key_buf.as_slice()) {
                        seeds.push(seed);
                    } else {
                        seen.insert(key_buf.clone(), vec![seed]);
                    }
                    break;
                }
            }
        }
    }

    let mut duplicates = Vec::new();
    for mut seeds in seen.into_values().filter(|seeds| seeds.len() > 1) {
        // Expand equal windows to maximal statement sequences before reporting.
        loop {
            let first = seeds[0];
            let Some(&next_id) = block_ids[first.block].get(first.end) else {
                break;
            };
            if !seeds
                .iter()
                .all(|seed| block_ids[seed.block].get(seed.end) == Some(&next_id))
            {
                break;
            }
            for seed in &mut seeds {
                seed.end += 1;
            }
        }
        let mut locations: Vec<_> = seeds.iter().map(|seed| location(blocks, *seed)).collect();
        locations.sort_unstable();
        locations.dedup();
        // A nested block can be visited through a larger statement too. One
        // source occurrence must never be reported as a clone of itself.
        if locations.len() < 2 {
            continue;
        }
        let first = seeds[0];
        duplicates.push(Duplicate {
            locations,
            code: blocks[first.block].statements[first.start..first.end]
                .iter()
                .map(|statement| statement.key.clone())
                .collect(),
        });
    }

    // Remove a report only if every occurrence is contained in a larger report.
    // Sort ties deterministically so HashMap iteration order cannot leak.
    duplicates.sort_by(|a, b| {
        let a_lines: usize = a.locations.iter().map(|l| l.end - l.start + 1).sum();
        let b_lines: usize = b.locations.iter().map(|l| l.end - l.start + 1).sum();
        b_lines
            .cmp(&a_lines)
            .then_with(|| a.locations.cmp(&b.locations))
    });
    let mut maximal: Vec<Duplicate> = Vec::new();
    let mut by_path: HashMap<PathBuf, Vec<usize>> = HashMap::new();
    for duplicate in duplicates {
        let contained = by_path
            .get(duplicate.locations[0].path.as_path())
            .is_some_and(|candidates| {
                candidates
                    .iter()
                    .any(|&idx| locations_contain(&maximal[idx].locations, &duplicate.locations))
            });
        if !contained {
            let idx = maximal.len();
            for location in &duplicate.locations {
                let entries = by_path.entry(location.path.clone()).or_default();
                if entries.last().copied() != Some(idx) {
                    entries.push(idx);
                }
            }
            maximal.push(duplicate);
        }
    }
    maximal.sort_by(|a, b| a.locations.cmp(&b.locations));
    maximal
}

#[derive(Debug, PartialEq, Eq)]
enum ScanOutcome {
    Clean,
    DuplicatesFound,
}

fn run_with_args<I, S, W>(args: I, out: &mut W) -> Result<ScanOutcome, String>
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString>,
    W: io::Write,
{
    let mut args = args.into_iter();
    let src_dir = PathBuf::from(args.next().map(Into::into).unwrap_or_else(|| "src".into()));
    if args.next().is_some() {
        return Err("usage: check_duplicates [directory]".into());
    }
    let blocks = load_blocks(&src_dir)?;
    let duplicates = find_duplicates(&blocks);
    if duplicates.is_empty() {
        let _ = writeln!(out, "Duplication check passed.");
        return Ok(ScanOutcome::Clean);
    }
    for duplicate in duplicates {
        let _ = writeln!(
            out,
            "Duplicated block ({MIN_LINES}+ code lines) in {} locations:",
            duplicate.locations.len()
        );
        for location in duplicate.locations {
            let _ = writeln!(
                out,
                "  {}:{}-{}",
                location.path.display(),
                location.start,
                location.end
            );
        }
        for statement in duplicate.code {
            let _ = writeln!(out, "  {statement}");
        }
        let _ = writeln!(out);
    }
    Ok(ScanOutcome::DuplicatesFound)
}

fn run() -> Result<ScanOutcome, String> {
    run_with_args(env::args_os().skip(1), &mut io::stdout().lock())
}

fn main() {
    match run() {
        Ok(ScanOutcome::Clean) => {}
        Ok(ScanOutcome::DuplicatesFound) => {
            eprintln!("Duplication check FAILED.");
            process::exit(1);
        }
        Err(error) => {
            eprintln!("error: {error}");
            process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(files: &[(&str, &str)]) -> Self {
            static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "rustshot_dup_test_{}_{}",
                std::process::id(),
                NEXT_ID.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            for (rel, content) in files {
                let target = dir.join(rel);
                fs::create_dir_all(target.parent().unwrap()).unwrap();
                fs::write(target, content).unwrap();
            }
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rustshot_dup_test_{tag}_{pid}",
            pid = std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn collect_all(dir: &std::path::Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        collect_rs_files(dir, &mut files).unwrap();
        files
    }

    // -----------------------------------------------------------------------
    // is_simple_call
    // -----------------------------------------------------------------------

    #[test]
    fn is_simple_call_accepts_identifier_and_literal_arguments() {
        let expr: syn::Expr = syn::parse_str("foo(x, 42)").unwrap();
        assert!(is_simple_call(&expr));
    }

    #[test]
    fn is_simple_call_accepts_reference_argument() {
        let expr: syn::Expr = syn::parse_str("foo(&x)").unwrap();
        assert!(is_simple_call(&expr));
    }

    #[test]
    fn is_simple_call_rejects_closure_argument() {
        let expr: syn::Expr = syn::parse_str("foo(|x| x + 1)").unwrap();
        assert!(!is_simple_call(&expr));
    }

    #[test]
    fn is_simple_call_rejects_method_call() {
        // MethodCall is not Call; must return false
        let expr: syn::Expr = syn::parse_str("x.foo()").unwrap();
        assert!(!is_simple_call(&expr));
    }

    #[test]
    fn is_simple_call_handles_field_paren_unary_tuple_and_complex_args() {
        for valid in ["f(obj.a.b, (x), -1, !flag, *ptr, (a, 1, &b))", "f()"] {
            let expr: syn::Expr = syn::parse_str(valid).unwrap();
            assert!(is_simple_call(&expr), "expected simple: {valid}");
        }
        for invalid in ["f(a + b)", "f(g())", "f((a, g()))"] {
            let expr: syn::Expr = syn::parse_str(invalid).unwrap();
            assert!(!is_simple_call(&expr), "expected complex: {invalid}");
        }
    }

    // -----------------------------------------------------------------------
    // code_lines
    // -----------------------------------------------------------------------

    #[test]
    fn code_lines_counts_zero_for_punctuation_only() {
        use proc_macro2::TokenStream;
        let tokens: TokenStream = "{ ; , }".parse().unwrap();
        let mut lines = Vec::new();
        code_lines(tokens, &mut lines);
        assert!(
            lines.is_empty(),
            "punctuation-only tokens produce no code lines"
        );
    }

    #[test]
    fn code_lines_stops_at_threshold_across_nested_groups() {
        let tokens = "first + second\n{\na + b\nc\nd\n( e\nf\ng )\n}\nlast"
            .parse()
            .unwrap();
        let mut lines = Vec::new();
        code_lines(tokens, &mut lines);
        assert_eq!(lines, [1, 3, 4, 5, 6]);
    }

    #[test]
    fn code_lines_skips_outer_and_inner_attributes_and_counts_nested_groups() {
        use proc_macro2::TokenStream;
        let tokens: TokenStream = "#[allow(dead_code)]\n#![allow(unused)]\n(\nalpha,\n123,\n)"
            .parse()
            .unwrap();
        let mut lines = Vec::new();
        code_lines(tokens, &mut lines);
        assert_eq!(lines.len(), 2);
    }

    // -----------------------------------------------------------------------
    // collect_rs_files & load_blocks
    // -----------------------------------------------------------------------

    #[test]
    fn collect_rs_files_includes_only_rs_extensions() {
        let dir = make_test_dir("collect");
        fs::write(dir.join("a.rs"), "").unwrap();
        fs::write(dir.join("b.py"), "").unwrap();
        fs::write(dir.join("c.txt"), "").unwrap();

        let files = collect_all(&dir);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].file_name().unwrap(), "a.rs");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn collect_rs_files_skips_target_and_git_directories() {
        let dir = make_test_dir("skip_dirs");
        fs::write(dir.join("root.rs"), "").unwrap();
        for skip in SKIP_DIRS {
            let sub = dir.join(skip);
            fs::create_dir_all(&sub).unwrap();
            fs::write(sub.join("hidden.rs"), "").unwrap();
        }

        let files = collect_all(&dir);
        assert_eq!(files.len(), 1, "only root.rs should be collected");
        assert_eq!(files[0].file_name().unwrap(), "root.rs");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn collect_rs_files_recurses_into_subdirectories() {
        let dir = make_test_dir("recurse");
        let sub = dir.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(dir.join("a.rs"), "").unwrap();
        fs::write(sub.join("b.rs"), "").unwrap();

        let files = collect_all(&dir);
        assert_eq!(files.len(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_blocks_reports_missing_empty_and_invalid_rust_inputs() {
        let empty = TempDir::new(&[("notes.txt", "hi")]);
        assert!(load_blocks(&empty.0.join("missing")).is_err());
        assert!(load_blocks(&empty.0)
            .err()
            .unwrap()
            .contains("no Rust source files found"));
        let broken = TempDir::new(&[("bad.rs", "fn bad( {")]);
        assert!(load_blocks(&broken.0).is_err());
    }

    #[test]
    fn collector_handles_macro_dsls_nested_items_and_simple_local_inits() {
        let shared = "a();\nb();\nc();\nd();\ne();";
        let code = format!(
            "dsl!((ignored) {{ not valid => {shared} }} {{ fn m1() {{ {shared} }} }});\n\
             fn outer() {{\n  a();\n  b();\n  fn inner() {{}}\n  c();\n  d();\n  e();\n}}\n\
             fn wrapped() {{\n  let uninit: i32;\n  println!(\"noop\");\n  let res = helper(\n    one,\n    two,\n    three,\n    four,\n    five,\n  );\n  let res2 = helper(\n    one,\n    two,\n    three,\n    four,\n    five,\n  );\n}}"
        );
        let dir = TempDir::new(&[
            ("a.rs", &code),
            ("b.rs", &format!("fn other() {{\n{shared}\n}}")),
        ]);
        let blocks = load_blocks(&dir.0).unwrap();
        let dups = find_duplicates(&blocks);
        assert_eq!(dups.len(), 1);
        assert_eq!(dups[0].locations.len(), 2);
    }

    #[test]
    fn sorted_containment_matches_nested_search_for_all_interval_subsets() {
        let intervals = [
            ("a.rs", 1, 3),
            ("a.rs", 1, 9),
            ("a.rs", 2, 4),
            ("a.rs", 3, 8),
            ("a.rs", 6, 11),
            ("b.rs", 1, 3),
            ("b.rs", 2, 2),
        ]
        .map(|(path, start, end)| Location {
            path: path.into(),
            start,
            end,
        });
        let subsets: Vec<Vec<_>> = (0..1usize << intervals.len())
            .map(|mask| {
                intervals
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| mask & (1 << index) != 0)
                    .map(|(_, location)| location.clone())
                    .collect()
            })
            .collect();
        for outer in &subsets {
            for inner in &subsets {
                let expected = inner.iter().all(|i| {
                    outer
                        .iter()
                        .any(|o| o.path == i.path && o.start <= i.start && o.end >= i.end)
                });
                assert_eq!(
                    locations_contain(outer, inner),
                    expected,
                    "{outer:?} vs {inner:?}"
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // find_duplicates (integration)
    // -----------------------------------------------------------------------

    #[test]
    fn find_duplicates_returns_empty_for_unique_code() {
        let dir = make_test_dir("no_dup");
        fs::write(dir.join("a.rs"), "fn unique_a() { let x: i32 = 1; }\n").unwrap();
        fs::write(dir.join("b.rs"), "fn unique_b() { let y: i32 = 2; }\n").unwrap();

        let blocks = load_blocks(&dir).unwrap();
        let dups = find_duplicates(&blocks);
        assert!(dups.is_empty(), "unique code must produce no duplicates");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn find_duplicates_detects_identical_five_statement_bodies() {
        // Two functions with different names but identical 5-statement bodies.
        // Each statement occupies one source line, so each contributes 1 code
        // line; the 5-code-line threshold is met after all five statements.
        let shared_body = "
    let dup_one: i32 = 10;
    let dup_two: i32 = dup_one + 20;
    let dup_three: i32 = dup_two * 3;
    let dup_four: i32 = dup_three - 4;
    let dup_five: i32 = dup_four / 5;
";
        let dir = make_test_dir("dup_bodies");
        fs::write(
            dir.join("a.rs"),
            format!("fn function_alpha() {{{shared_body}}}\n"),
        )
        .unwrap();
        fs::write(
            dir.join("b.rs"),
            format!("fn function_beta() {{{shared_body}}}\n"),
        )
        .unwrap();

        let blocks = load_blocks(&dir).unwrap();
        let dups = find_duplicates(&blocks);
        assert!(
            !dups.is_empty(),
            "identical 5-statement function bodies must be flagged"
        );
        // The duplicate must point at both files.
        let locs = &dups[0].locations;
        let paths: Vec<_> = locs.iter().map(|l| l.path.file_name().unwrap()).collect();
        assert!(paths.contains(&std::ffi::OsStr::new("a.rs")));
        assert!(paths.contains(&std::ffi::OsStr::new("b.rs")));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn find_duplicates_suppresses_contained_subsets_and_orders_deterministically() {
        let dir = make_test_dir("maximal_and_order");
        let six_lines = "
    let step_one: i32 = 1;
    let step_two: i32 = step_one + 2;
    let step_three: i32 = step_two + 3;
    let step_four: i32 = step_three + 4;
    let step_five: i32 = step_four + 5;
    let step_six: i32 = step_five + 6;
";
        let five_lines = "
    let step_two: i32 = step_one + 2;
    let step_three: i32 = step_two + 3;
    let step_four: i32 = step_three + 4;
    let step_five: i32 = step_four + 5;
    let step_six: i32 = step_five + 6;
";
        let other_five = "
    let other_a: i32 = 11;
    let other_b: i32 = other_a + 12;
    let other_c: i32 = other_b + 13;
    let other_d: i32 = other_c + 14;
    let other_e: i32 = other_d + 15;
";
        fs::write(
            dir.join("a.rs"),
            format!("fn f1() {{{six_lines}}}\nfn o1() {{{other_five}}}\n"),
        )
        .unwrap();
        fs::write(
            dir.join("b.rs"),
            format!("fn f2() {{{six_lines}}}\nfn o2() {{{other_five}}}\n"),
        )
        .unwrap();
        fs::write(
            dir.join("c.rs"),
            format!("fn f3() {{ let step_one: i32 = 99; {five_lines} }}\n"),
        )
        .unwrap();

        let blocks = load_blocks(&dir).unwrap();
        let dups = find_duplicates(&blocks);
        // Should report the 6-statement duplicate (a, b), the 5-statement tail (a, b, c) since c is NOT in (a,b)'s 6-stmt match,
        // and the independent other_five duplicate (a, b) — ordered deterministically by sorted locations.
        assert_eq!(dups.len(), 3);
        assert!(dups.windows(2).all(|w| w[0].locations <= w[1].locations));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn find_duplicates_handles_single_multiline_statement_at_min_lines() {
        let dir = make_test_dir("single_multiline");
        let multiline_stmt = "let chain = 1i32\n  .saturating_add(2)\n  .saturating_add(3)\n  .saturating_add(4)\n  .saturating_add(5);";
        fs::write(
            dir.join("a.rs"),
            format!("fn m1() {{\n{multiline_stmt}\n}}\n"),
        )
        .unwrap();
        fs::write(
            dir.join("b.rs"),
            format!("fn m2() {{\n{multiline_stmt}\n}}\n"),
        )
        .unwrap();

        let blocks = load_blocks(&dir).unwrap();
        let dups = find_duplicates(&blocks);
        assert_eq!(dups.len(), 1);
        assert_eq!(dups[0].locations.len(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn find_duplicates_expands_clones_handles_self_nesting_and_maximal_containment() {
        let base = "s1();\ns2();\ns3();\ns4();\ns5();";
        let code = format!(
            "fn f1() {{\n{base}\ns6();\ns7();\n}}\n\
             fn f2() {{\n{base}\ns6();\ns7();\ndiverge();\n}}\n\
             fn f3() {{\n{base}\nother();\n}}\n\
             fn self_nested() {{\nif true {{\nonly1();\nonly2();\nonly3();\nonly4();\nonly5();\n}}\n}}"
        );
        let dir = TempDir::new(&[("a.rs", &code)]);
        let blocks = load_blocks(&dir.0).unwrap();
        let dups = find_duplicates(&blocks);
        assert_eq!(dups.len(), 2);
        assert_eq!(dups[0].code.len(), 5);
        assert_eq!(dups[0].locations.len(), 3);
        assert_eq!(dups[1].code.len(), 6);
        assert_eq!(dups[1].locations.len(), 2);
    }

    #[test]
    fn run_with_args_reports_pass_duplicates_and_cli_errors() {
        let clean = TempDir::new(&[("a.rs", "fn clean() { let x = 1; }")]);
        let mut out = Vec::new();
        assert_eq!(run_with_args([&clean.0], &mut out), Ok(ScanOutcome::Clean));
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("Duplication check passed."));

        let body = "s1();\ns2();\ns3();\ns4();\ns5();";
        let dup = TempDir::new(&[
            ("a.rs", &format!("fn one() {{\n{body}\n}}")),
            ("b.rs", &format!("fn two() {{\n{body}\n}}")),
        ]);
        let mut dup_out = Vec::new();
        assert_eq!(
            run_with_args([&dup.0], &mut dup_out),
            Ok(ScanOutcome::DuplicatesFound)
        );
        let report = String::from_utf8(dup_out).unwrap();
        assert!(report.contains("Duplicated block (5+ code lines) in 2 locations:"));
        assert!(report.contains("s1 () ;"));

        let mut err_out = Vec::new();
        let err = run_with_args(["a", "b"], &mut err_out).unwrap_err();
        assert_eq!(err, "usage: check_duplicates [directory]");
    }
}
