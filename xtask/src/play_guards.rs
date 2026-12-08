//! Structural checks for `lib/play` clippy configuration and run-thread `Pipeline` wrappers.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use proc_macro2::{TokenStream, TokenTree};
use syn::ext::IdentExt;
use syn::visit::{self, Visit};
use syn::{Attribute, ExprMethodCall, ExprPath, ItemFn, ItemMod, Macro, UseTree};

use crate::error::Error;

const FORBIDDEN_METHODS: &[&str] = &["commit_at", "changing", "settle"];
const REQUIRED_PLAY_PATHS: &[&str] = &[
    "profluens_core::pipeline::Pipeline::commit_at",
    "profluens_core::pipeline::Pipeline::changing",
    "profluens_core::pipeline::Pipeline::settle",
];
const WRAPPER_COMMIT_AT: &str = "commit_at_from_run_thread";
const WRAPPER_CHANGING: &str = "changing_from_run_thread";

#[derive(Debug)]
pub enum GuardError {
    TomlParse { file: &'static str, source: toml::de::Error },
    NotTable { file: &'static str },
    NotArray { file: &'static str, key: String },
    BadEntry { file: &'static str, key: String, detail: String },
    EmptyRootToml,
    EmptyPlayToml,
    RustParse { path: PathBuf, source: syn::Error },
    Missing(Vec<String>),
    Violations(Vec<String>),
}

impl fmt::Display for GuardError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GuardError::TomlParse { file, source } => {
                write!(formatter, "failed to parse {file} ({source})")
            }
            GuardError::NotTable { file } => {
                write!(formatter, "{file} root must be a TOML table")
            }
            GuardError::NotArray { file, key } => {
                write!(formatter, "{file} field `{key}` must be an array")
            }
            GuardError::BadEntry { file, key, detail } => {
                write!(formatter, "{file} field `{key}` has invalid entry ({detail})")
            }
            GuardError::EmptyRootToml => {
                write!(formatter, "root clippy.toml has no disallowed-* entries")
            }
            GuardError::EmptyPlayToml => {
                write!(formatter, "lib/play/clippy.toml has no disallowed-* entries")
            }
            GuardError::RustParse { path, source } => {
                write!(formatter, "failed to parse {} ({source})", path.display())
            }
            GuardError::Missing(entries) => {
                write!(
                    formatter,
                    "Missing clippy.toml entries in lib/play/clippy.toml\n{}",
                    entries.join("\n")
                )
            }
            GuardError::Violations(entries) => {
                write!(
                    formatter,
                    "Direct Pipeline commit_at/changing/settle guard violations\n{}",
                    entries.join("\n")
                )
            }
        }
    }
}

impl std::error::Error for GuardError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            GuardError::TomlParse { source, .. } => Some(source),
            GuardError::RustParse { source, .. } => Some(source),
            _ => None,
        }
    }
}

pub fn check(root: &Path) -> Result<(), Error> {
    let root_clippy_path = root.join("clippy.toml");
    let play_clippy_path = root.join("lib/play/clippy.toml");
    let root_toml = fs::read_to_string(&root_clippy_path)
        .map_err(|source| Error::Io { path: root_clippy_path.clone(), source })?;
    let play_toml = fs::read_to_string(&play_clippy_path)
        .map_err(|source| Error::Io { path: play_clippy_path.clone(), source })?;

    check_clippy_toml_subset(&root_toml, &play_toml).map_err(Error::Guard)?;

    let play_src_dir = root.join("lib/play/src");
    check_play_source_tree(&play_src_dir)?;
    Ok(())
}

fn collect_disallowed_tables(
    raw_toml: &str,
    file: &'static str,
) -> Result<BTreeMap<String, BTreeSet<String>>, GuardError> {
    let parsed: toml::Value =
        toml::from_str(raw_toml).map_err(|source| GuardError::TomlParse { file, source })?;
    let Some(table) = parsed.as_table() else {
        return Err(GuardError::NotTable { file });
    };
    let mut tables = BTreeMap::new();
    for (key, value) in table {
        if !key.starts_with("disallowed-") {
            continue;
        }
        let Some(entries) = value.as_array() else {
            return Err(GuardError::NotArray { file, key: key.clone() });
        };
        let mut paths = BTreeSet::new();
        for entry in entries {
            let path = match entry {
                toml::Value::String(text) => text.as_str(),
                toml::Value::Table(item) => item
                    .get("path")
                    .and_then(toml::Value::as_str)
                    .ok_or_else(|| GuardError::BadEntry {
                        file,
                        key: key.clone(),
                        detail: "table entry is missing string field `path`".to_owned(),
                    })?,
                _ => {
                    return Err(GuardError::BadEntry {
                        file,
                        key: key.clone(),
                        detail: format!("unsupported entry {entry}"),
                    });
                }
            };
            paths.insert(path.to_owned());
        }
        tables.insert(key.clone(), paths);
    }
    Ok(tables)
}

fn check_clippy_toml_subset(root_toml: &str, play_toml: &str) -> Result<(), GuardError> {
    let root_tables = collect_disallowed_tables(root_toml, "clippy.toml")?;
    let play_tables = collect_disallowed_tables(play_toml, "lib/play/clippy.toml")?;

    let root_total: usize = root_tables.values().map(BTreeSet::len).sum();
    if root_total == 0 {
        return Err(GuardError::EmptyRootToml);
    }
    let play_total: usize = play_tables.values().map(BTreeSet::len).sum();
    if play_total == 0 {
        return Err(GuardError::EmptyPlayToml);
    }

    let mut missing = Vec::new();
    for (table_name, root_entries) in &root_tables {
        let play_entries = play_tables.get(table_name);
        for entry in root_entries {
            if !play_entries.is_some_and(|set| set.contains(entry)) {
                missing.push(format!("{table_name}|{entry}"));
            }
        }
    }
    let play_methods = play_tables.get("disallowed-methods");
    for required in REQUIRED_PLAY_PATHS {
        if !play_methods.is_some_and(|set| set.contains(*required)) {
            missing.push(format!("disallowed-methods|{required} (required profluens-play guard)"));
        }
    }
    if !missing.is_empty() {
        return Err(GuardError::Missing(missing));
    }
    Ok(())
}

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), Error> {
    let entries =
        fs::read_dir(dir).map_err(|source| Error::Io { path: dir.to_path_buf(), source })?;
    for entry in entries {
        let entry = entry.map_err(|source| Error::Io { path: dir.to_path_buf(), source })?;
        let path = entry.path();
        if path.is_dir() {
            collect_rust_files(&path, out)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
    Ok(())
}

fn is_forbidden_method(ident: &str) -> bool {
    FORBIDDEN_METHODS.contains(&ident)
}

struct FileGuardVisitor {
    file_label: String,
    is_root_player_rs: bool,
    module_depth: usize,
    fn_depth: usize,
    in_wrapper_body: bool,
    seen_commit_wrapper: usize,
    seen_changing_wrapper: usize,
    violations: Vec<String>,
}

impl FileGuardVisitor {
    fn new(file_label: String, is_root_player_rs: bool) -> Self {
        Self {
            file_label,
            is_root_player_rs,
            module_depth: 0,
            fn_depth: 0,
            in_wrapper_body: false,
            seen_commit_wrapper: 0,
            seen_changing_wrapper: 0,
            violations: Vec::new(),
        }
    }

    fn record(&mut self, detail: String) {
        if !self.in_wrapper_body {
            self.violations.push(format!("{} {detail}", self.file_label));
        }
    }

    fn record_always(&mut self, detail: String) {
        self.violations.push(format!("{} {detail}", self.file_label));
    }

    fn scan_macro_tokens(&mut self, tokens: TokenStream) {
        if self.in_wrapper_body {
            return;
        }
        for tree in tokens {
            match tree {
                TokenTree::Group(group) => self.scan_macro_tokens(group.stream()),
                TokenTree::Ident(ident) => {
                    let name = ident.unraw().to_string();
                    if is_forbidden_method(&name) {
                        self.record(format!("forbidden Pipeline method `{name}` inside macro"));
                    }
                }
                TokenTree::Punct(_) | TokenTree::Literal(_) => {}
            }
        }
    }
}

impl<'ast> Visit<'ast> for FileGuardVisitor {
    fn visit_attribute(&mut self, node: &'ast Attribute) {
        if node.path().get_ident().is_some_and(|attr_ident| attr_ident.unraw() == "path") {
            self.record_always("forbids `#[path = ...]` attribute under lib/play/src".to_owned());
        }
        visit::visit_attribute(self, node);
    }

    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        self.module_depth += 1;
        visit::visit_item_mod(self, node);
        self.module_depth -= 1;
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        let fn_name = node.sig.ident.unraw().to_string();
        let is_commit_wrapper = fn_name == WRAPPER_COMMIT_AT;
        let is_changing_wrapper = fn_name == WRAPPER_CHANGING;
        let is_wrapper_name = is_commit_wrapper || is_changing_wrapper;

        let allowed_wrapper = if is_wrapper_name {
            let at_player_root =
                self.is_root_player_rs && self.module_depth == 0 && self.fn_depth == 0;
            if is_commit_wrapper {
                self.seen_commit_wrapper += 1;
            }
            if is_changing_wrapper {
                self.seen_changing_wrapper += 1;
            }
            let count = if is_commit_wrapper {
                self.seen_commit_wrapper
            } else {
                self.seen_changing_wrapper
            };
            if !at_player_root || count > 1 {
                self.record_always(format!("duplicate or misplaced wrapper function `{fn_name}`"));
                false
            } else {
                true
            }
        } else {
            false
        };

        let prev_in_wrapper = self.in_wrapper_body;
        self.fn_depth += 1;
        if allowed_wrapper {
            self.in_wrapper_body = true;
        }
        visit::visit_item_fn(self, node);
        self.fn_depth -= 1;
        self.in_wrapper_body = prev_in_wrapper;
    }

    fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
        let method_name = node.method.unraw().to_string();
        if is_forbidden_method(&method_name) {
            self.record(format!("direct `.{method_name}(..)` call outside run-thread wrappers"));
        }
        visit::visit_expr_method_call(self, node);
    }

    fn visit_expr_path(&mut self, node: &'ast ExprPath) {
        if let Some(last_segment) = node.path.segments.last() {
            let ident_name = last_segment.ident.unraw().to_string();
            if is_forbidden_method(&ident_name)
                && (node.qself.is_some() || node.path.segments.len() >= 2)
            {
                self.record(format!(
                    "direct `::{ident_name}` path reference outside run-thread wrappers"
                ));
            }
        }
        visit::visit_expr_path(self, node);
    }

    fn visit_use_tree(&mut self, node: &'ast UseTree) {
        match node {
            UseTree::Name(use_name) => {
                let ident_name = use_name.ident.unraw().to_string();
                if is_forbidden_method(&ident_name) {
                    self.record(format!("forbidden import of `{ident_name}`"));
                }
            }
            UseTree::Rename(use_rename) => {
                let ident_name = use_rename.ident.unraw().to_string();
                if is_forbidden_method(&ident_name) {
                    self.record(format!("forbidden renamed import of `{ident_name}`"));
                }
            }
            _ => {}
        }
        visit::visit_use_tree(self, node);
    }

    fn visit_macro(&mut self, node: &'ast Macro) {
        if node
            .path
            .segments
            .last()
            .is_some_and(|last_segment| last_segment.ident.unraw() == "include")
        {
            self.record_always("forbids `include!` macro under lib/play/src".to_owned());
        }
        self.scan_macro_tokens(node.tokens.clone());
        visit::visit_macro(self, node);
    }
}

fn check_single_source(
    path: &Path,
    source: &str,
    is_root_player_rs: bool,
) -> Result<(usize, usize, Vec<String>), GuardError> {
    let syntax = syn::parse_file(source).map_err(|parse_err| GuardError::RustParse {
        path: path.to_path_buf(),
        source: parse_err,
    })?;
    let mut visitor = FileGuardVisitor::new(path.display().to_string(), is_root_player_rs);
    visitor.visit_file(&syntax);
    Ok((visitor.seen_commit_wrapper, visitor.seen_changing_wrapper, visitor.violations))
}

fn check_play_source_tree(play_src_dir: &Path) -> Result<(), Error> {
    let mut files = Vec::new();
    collect_rust_files(play_src_dir, &mut files)?;
    files.sort();
    let root_player_rs = play_src_dir.join("player.rs");

    let mut total_commit_wrappers = 0usize;
    let mut total_changing_wrappers = 0usize;
    let mut all_violations = Vec::new();

    for path in files {
        let source =
            fs::read_to_string(&path).map_err(|source| Error::Io { path: path.clone(), source })?;
        let is_root_player = path == root_player_rs;
        let (commit_count, changing_count, violations) =
            check_single_source(&path, &source, is_root_player).map_err(Error::Guard)?;
        total_commit_wrappers += commit_count;
        total_changing_wrappers += changing_count;
        all_violations.extend(violations);
    }

    if total_commit_wrappers != 1 {
        all_violations.push(format!(
            "expected exactly 1 `{WRAPPER_COMMIT_AT}` in lib/play/src/player.rs, found {total_commit_wrappers}"
        ));
    }
    if total_changing_wrappers != 1 {
        all_violations.push(format!(
            "expected exactly 1 `{WRAPPER_CHANGING}` in lib/play/src/player.rs, found {total_changing_wrappers}"
        ));
    }

    if !all_violations.is_empty() {
        return Err(Error::Guard(GuardError::Violations(all_violations)));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::error::Error as StdError;

    use super::*;

    const BASE_ROOT_TOML: &str = r#"
disallowed-methods = [
    { path = "std::fs::read", reason = "test" },
]
disallowed-types = [
    { path = "std::fs::File", reason = "test" },
]
"#;

    const BASE_PLAY_TOML: &str = r#"
disallowed-methods = [
    { path = "std::fs::read", reason = "test" },
    { path = "profluens_core::pipeline::Pipeline::commit_at", reason = "test" },
    { path = "profluens_core::pipeline::Pipeline::changing", reason = "test" },
    { path = "profluens_core::pipeline::Pipeline::settle", reason = "test" },
]
disallowed-types = [
    { path = "std::fs::File", reason = "test" },
]
"#;

    #[test]
    fn clippy_subset_rejects_empty_plain_string_multi_entry_and_wrong_table() {
        assert!(check_clippy_toml_subset(BASE_ROOT_TOML, BASE_PLAY_TOML).is_ok());

        // Empty or comment-only lib/play/clippy.toml must fail with EmptyPlayToml.
        assert!(matches!(
            check_clippy_toml_subset(BASE_ROOT_TOML, ""),
            Err(GuardError::EmptyPlayToml)
        ));
        assert!(matches!(
            check_clippy_toml_subset(BASE_ROOT_TOML, "# only comments\n"),
            Err(GuardError::EmptyPlayToml)
        ));
        assert!(matches!(
            check_clippy_toml_subset("", BASE_PLAY_TOML),
            Err(GuardError::EmptyRootToml)
        ));

        // Plain-string entries must be parsed and checked.
        let plain_root = r#"
disallowed-methods = [
    "std::zz::plain_string",
    { path = "std::fs::read", reason = "test" },
]
"#;
        assert!(matches!(
            check_clippy_toml_subset(plain_root, BASE_PLAY_TOML),
            Err(GuardError::Missing(_))
        ));
        let plain_play = format!("{BASE_PLAY_TOML}\n").replace(
            "disallowed-methods = [",
            "disallowed-methods = [\n    \"std::zz::plain_string\",",
        );
        assert!(check_clippy_toml_subset(plain_root, &plain_play).is_ok());

        // Two entries on one line must both be checked.
        let two_on_line = r#"
disallowed-methods = [{ path = "std::fs::read", reason = "a" }, { path = "std::fs::write", reason = "b" }]
"#;
        assert!(matches!(
            check_clippy_toml_subset(two_on_line, BASE_PLAY_TOML),
            Err(GuardError::Missing(_))
        ));

        // Wrong table must fail with Missing.
        let wrong_table_play = r#"
disallowed-methods = [
    { path = "std::fs::read", reason = "test" },
    { path = "std::fs::File", reason = "wrong table" },
    { path = "profluens_core::pipeline::Pipeline::commit_at", reason = "test" },
    { path = "profluens_core::pipeline::Pipeline::changing", reason = "test" },
    { path = "profluens_core::pipeline::Pipeline::settle", reason = "test" },
]
disallowed-types = []
"#;
        assert!(matches!(
            check_clippy_toml_subset(BASE_ROOT_TOML, wrong_table_play),
            Err(GuardError::Missing(_))
        ));
    }

    #[test]
    fn guard_error_variants_and_sources() {
        let parse_err = check_clippy_toml_subset("not = [valid", BASE_PLAY_TOML).unwrap_err();
        assert!(matches!(parse_err, GuardError::TomlParse { file: "clippy.toml", .. }));
        assert!(parse_err.source().is_some());
        let wrapped = Error::Guard(parse_err);
        assert!(wrapped.source().is_some());

        let not_array_err =
            check_clippy_toml_subset("disallowed-methods = \"nope\"", BASE_PLAY_TOML).unwrap_err();
        assert!(matches!(
            not_array_err,
            GuardError::NotArray { file: "clippy.toml", ref key } if key == "disallowed-methods"
        ));

        let bad_entry_err =
            check_clippy_toml_subset("disallowed-methods = [42]", BASE_PLAY_TOML).unwrap_err();
        assert!(matches!(
            bad_entry_err,
            GuardError::BadEntry { file: "clippy.toml", ref key, .. } if key == "disallowed-methods"
        ));

        let missing_path_err = check_clippy_toml_subset(
            "disallowed-methods = [{ reason = \"missing path\" }]",
            BASE_PLAY_TOML,
        )
        .unwrap_err();
        assert!(matches!(missing_path_err, GuardError::BadEntry { file: "clippy.toml", .. }));

        let rust_parse_err =
            check_single_source(Path::new("lib/play/src/broken.rs"), "fn (", false).unwrap_err();
        assert!(matches!(
            rust_parse_err,
            GuardError::RustParse { ref path, .. } if path == Path::new("lib/play/src/broken.rs")
        ));
        assert!(rust_parse_err.source().is_some());
    }

    #[test]
    fn ast_guard_catches_all_text_bypasses_and_allows_real_wrappers() {
        let valid_player = r#"
fn commit_at_from_run_thread(pipe: &mut Pipeline) {
    let _brace = "{";
    pipe.commit_at();
}
fn changing_from_run_thread(pipe: &mut Pipeline) -> bool {
    pipe.changing()
}
fn other_fn() {
    let _text = "pipe.settle() Pipeline::changing";
}
"#;
        let player_path = Path::new("lib/play/src/player.rs");
        let (commit_cnt, changing_cnt, violations) =
            check_single_source(player_path, valid_player, true).unwrap();
        assert_eq!((commit_cnt, changing_cnt), (1, 1));
        assert!(violations.is_empty(), "unexpected violations {violations:?}");

        let bypass_cases = [
            ("alias UFCS", "use foo::Pipeline as P; fn func(pipe: &mut P) { P::settle(pipe); }"),
            ("fn item ref", "fn func() { let _item = Pipeline::changing; }"),
            ("qualified self", "fn func(pipe: &mut Pipeline) { <Pipeline>::settle(pipe); }"),
            (
                "slash in string",
                r#"fn func(pipe: &mut Pipeline) { let _txt = "//"; pipe.settle(); }"#,
            ),
            ("split across lines", "fn func(pipe: &mut Pipeline) { Pipeline::\n settle(pipe); }"),
            (
                "block comment before paren",
                "fn func(pipe: &mut Pipeline) { pipe.settle/* x */(); }",
            ),
            ("turbofish", "fn func(pipe: &mut Pipeline) { Pipeline::settle::<>(pipe); }"),
            ("inside macro", "fn func(pipe: &mut Pipeline) { assert!(pipe.changing()); }"),
            (
                "unbalanced brace in wrapper string",
                r#"
fn commit_at_from_run_thread(pipe: &mut Pipeline) {
    let _brace = "{";
    pipe.commit_at();
}
fn outside(pipe: &mut Pipeline) {
    pipe.changing();
}
"#,
            ),
            (
                "duplicate wrapper in player.rs",
                r#"
fn changing_from_run_thread(pipe: &mut Pipeline) -> bool { pipe.changing() }
fn sneaky() {
    fn changing_from_run_thread(pipe: &mut Pipeline) -> bool { pipe.changing() }
}
"#,
            ),
        ];

        for (label, code) in bypass_cases {
            let (_, _, found) = check_single_source(player_path, code, true).unwrap();
            assert!(!found.is_empty(), "AST guard missed bypass case {label}");
        }

        // A wrapper in a nested sub/player.rs must also be rejected.
        let sub_player =
            "fn changing_from_run_thread(pipe: &mut Pipeline) -> bool { pipe.changing() }";
        let (_, _, found) =
            check_single_source(Path::new("lib/play/src/sub/player.rs"), sub_player, false)
                .unwrap();
        assert!(!found.is_empty(), "AST guard missed wrapper in sub/player.rs");
    }

    #[test]
    fn ast_guard_catches_raw_idents_macro_passthrough_path_and_include() {
        let player_path = Path::new("lib/play/src/player.rs");
        let bypass_cases = [
            ("raw method call", "fn func(pipe: &mut Pipeline) { pipe.r#changing(); }"),
            ("raw path call", "fn func(pipe: &mut Pipeline) { Pipeline::r#settle(pipe); }"),
            ("raw use import", "use foo::r#commit_at;"),
            (
                "macro ident passthrough",
                "fn func(pipe: &mut Pipeline) { zz_call!(pipe, changing); }",
            ),
            (
                "raw macro ident passthrough",
                "fn func(pipe: &mut Pipeline) { zz_call!(pipe, r#settle); }",
            ),
            ("path attribute", "#[path = \"../outside.rs\"] mod outside;"),
            ("raw path attribute", "#[r#path = \"../outside.rs\"] mod outside;"),
            ("include macro", "include!(\"../inc.rs\");"),
            ("qualified raw include macro", "core::r#include!(\"../inc.rs\");"),
            (
                "path attribute inside wrapper",
                r#"
fn commit_at_from_run_thread(pipe: &mut Pipeline) {
    #[path = "../outside.rs"]
    mod sneaky;
    pipe.commit_at();
}
"#,
            ),
            (
                "include macro inside wrapper",
                r#"
fn changing_from_run_thread(pipe: &mut Pipeline) -> bool {
    include!("../inc.rs");
    pipe.changing()
}
"#,
            ),
            (
                "duplicate raw wrapper in player.rs",
                r#"
fn changing_from_run_thread(pipe: &mut Pipeline) -> bool { pipe.changing() }
fn sneaky() {
    fn r#changing_from_run_thread(pipe: &mut Pipeline) -> bool { pipe.changing() }
}
"#,
            ),
        ];

        for (label, code) in bypass_cases {
            let (_, _, found) = check_single_source(player_path, code, true).unwrap();
            assert!(!found.is_empty(), "AST guard missed bypass case {label}");
        }
    }
}
