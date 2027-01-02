//! Dependency direction: the core modules define ports and never refer to the
//! adapters that implement them.

use std::fs;
use std::path::Path;

use proc_macro2::{Delimiter, Spacing, TokenStream, TokenTree};

/// Modules that must stay independent of the adapters.
const CORE: [&str; 6] = [
    "transaction",
    "resolution",
    "policy",
    "lockfile",
    "history",
    "shared",
];
const ADAPTERS: [&str; 3] = ["git", "nix", "cli"];

/// Identifiers and punctuation with their line numbers. Comments and literals
/// are left out.
fn tokens(source: &str) -> Vec<(usize, String)> {
    let mut tokens = Vec::new();
    flatten(source.parse().unwrap(), &mut tokens);
    tokens
}

fn flatten(stream: TokenStream, tokens: &mut Vec<(usize, String)>) {
    let mut path_separator = false;
    for tree in stream {
        let line = tree.span().start().line;
        match tree {
            TokenTree::Group(group) => {
                let (open, close) = match group.delimiter() {
                    Delimiter::Brace => ("{", "}"),
                    _ => ("(", ")"),
                };
                tokens.push((line, open.to_owned()));
                flatten(group.stream(), tokens);
                tokens.push((group.span_close().start().line, close.to_owned()));
            }
            // `::` is two joined colons.
            TokenTree::Punct(punct) if path_separator && punct.as_char() == ':' => {
                tokens.last_mut().unwrap().1.push(':');
                path_separator = false;
                continue;
            }
            TokenTree::Punct(punct) => {
                tokens.push((line, punct.as_char().to_string()));
                path_separator = punct.as_char() == ':' && punct.spacing() == Spacing::Joint;
                continue;
            }
            TokenTree::Ident(ident) => tokens.push((line, ident.to_string())),
            TokenTree::Literal(_) => (),
        }
        path_separator = false;
    }
}

/// Reads the path or `use` tree that starts at `index`, relative to `base`, and
/// adds every path it names to `paths`. Returns the index after it.
fn read_path(
    tokens: &[(usize, String)],
    mut index: usize,
    mut base: Vec<String>,
    paths: &mut Vec<(usize, Vec<String>)>,
) -> usize {
    let text = |index: usize| tokens.get(index).map_or("", |(_, text)| text.as_str());
    let line = tokens.get(index).map_or(0, |(line, _)| *line);
    loop {
        match text(index) {
            "{" => {
                index += 1;
                while !matches!(text(index), "}" | "") {
                    index = read_path(tokens, index, base.clone(), paths);
                    // Skip `as alias` and the comma.
                    while !matches!(text(index), "," | "}" | "") {
                        index += 1;
                    }
                    if text(index) == "," {
                        index += 1;
                    }
                }
                return index + 1;
            }
            "crate" => base.clear(),
            "super" => {
                base.pop();
            }
            "self" => (),
            // A turbofish: the path ended before it.
            "<" => break,
            segment => base.push(segment.to_owned()),
        }
        index += 1;
        if text(index) != "::" {
            break;
        }
        index += 1;
    }
    paths.push((line, base));
    index
}

/// The references to adapter modules in the source of `module`.
fn violations(module: &[&str], source: &str) -> Vec<String> {
    let tokens = tokens(source);
    let text = |index: usize| tokens.get(index).map_or("", |(_, text)| text.as_str());
    let mut current: Vec<String> = module.iter().map(|&name| name.to_owned()).collect();
    // The brace depth at which each inline module was opened.
    let mut inline = Vec::new();
    let mut depth = 0_usize;
    let mut paths = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        match text(index) {
            "mod" if text(index + 2) == "{" => {
                current.push(text(index + 1).to_owned());
                inline.push(depth);
                index += 2;
                continue;
            }
            "{" => depth += 1,
            "}" => {
                depth = depth.saturating_sub(1);
                if inline.last() == Some(&depth) {
                    inline.pop();
                    current.pop();
                }
            }
            "crate" | "super" | "self"
                if matches!(text(index + 1), "::" | "as")
                    && (index == 0 || text(index - 1) != "::") =>
            {
                // `pub(in super)` names a module without bringing it into scope.
                let visibility = index > 0 && text(index - 1) == "in";
                let named = paths.len();
                index = read_path(&tokens, index, current.clone(), &mut paths);
                if visibility {
                    paths.truncate(named);
                }
                continue;
            }
            _ => (),
        }
        index += 1;
    }
    paths
        .into_iter()
        .filter(|(_, path)| {
            // The crate root under another name, or its glob, brings the
            // adapters into scope.
            path.first()
                .is_none_or(|first| first == "*" || ADAPTERS.contains(&first.as_str()))
        })
        .map(|(line, path)| format!("line {line}: crate::{}", path.join("::")))
        .collect()
}

/// Checks every Rust file under `directory`, whose module path is `module`, and
/// returns how many there were.
fn check_directory(directory: &Path, module: &[&str], found: &mut Vec<String>) -> usize {
    let mut files = 0;
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_stem().unwrap().to_str().unwrap();
        if path.is_dir() {
            files += check_directory(&path, &[module, &[name]].concat(), found);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            let mut child = module.to_vec();
            if name != "mod" {
                child.push(name);
            }
            let source = fs::read_to_string(&path).unwrap();
            found.extend(
                violations(&child, &source)
                    .into_iter()
                    .map(|violation| format!("{}: {violation}", path.display())),
            );
            files += 1;
        }
    }
    files
}

#[test]
fn core_modules_do_not_depend_on_adapters() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = Vec::new();
    for module in CORE {
        let files = check_directory(&source.join(module), &[module], &mut found);
        assert!(files > 0, "no source files in {module}");
    }
    assert!(found.is_empty(), "{}", found.join("\n"));
}

#[test]
fn the_dependency_check_finds_every_form_of_reference() {
    let cases: [(&[&str], &str, &[&str]); 15] = [
        (&["policy"], "use crate::git::GitError;", &["git::GitError"]),
        (&["policy"], "use crate::{git, shared};", &["git"]),
        (
            &["policy"],
            "use crate::{\n    shared::{self, signal},\n    nix::{NixCliAdapter as Nix, self},\n    cli,\n};",
            &["nix::NixCliAdapter", "nix", "cli"],
        ),
        (&["policy"], "fn f() { crate::nix::f(); }", &["nix::f"]),
        (
            &["policy"],
            "fn f() { assert!(crate::cli::run()); }",
            &["cli::run"],
        ),
        (
            &["policy"],
            "type T = Vec<crate::git::Error>;",
            &["git::Error"],
        ),
        (
            &["transaction"],
            "use super::git::run_git;",
            &["git::run_git"],
        ),
        (
            &["transaction", "update"],
            "fn f() { super::super::nix::f::<u8>(); }",
            &["nix::f"],
        ),
        (
            &["transaction", "update"],
            "use super::super::{cli::CliError, shared};",
            &["cli::CliError"],
        ),
        (
            &["resolution"],
            "mod tests {\n    fn f() {}\n    use super::super::git;\n}\nuse super::nix;",
            &["git", "nix"],
        ),
        (&["policy"], "use crate::*;", &["*"]),
        (&["policy"], "use crate as root;", &[""]),
        (&["policy"], "use super as root;", &[""]),
        (&["policy"], "use super::{self as root, shared};", &[""]),
        (
            &["transaction", "update"],
            "use super::super as root;",
            &[""],
        ),
    ];
    for (module, source, expected) in cases {
        let found: Vec<String> = violations(module, source)
            .iter()
            .map(|violation| violation.split_once("crate::").unwrap().1.to_owned())
            .collect();
        assert_eq!(found, expected, "{source}");
    }
}

#[test]
fn the_dependency_check_ignores_what_is_not_a_reference() {
    let source = r##"
        // use crate::git;
        /* use crate::nix; /* nested */ crate::cli::run(); */
        pub(crate) fn f<'a>(text: &'a str) -> char {
            let git = "crate::git::x \" crate::nix::y";
            let raw = r#"a " crate::cli::z"#;
            let quote = '"';
            let escaped = '\'';
            crate::shared::signal::check_interrupted(git, raw);
            git.len();
            quote
        }
        pub(in super::super) struct Shared;
        pub(crate) struct Own;
        mod tests {
            use super as outer;
            use super::{self as again, git::Local as Other};
            use super::git::Local;
            use super::*;
        }
    "##;
    assert_eq!(violations(&["resolution"], source), Vec::<String>::new());
    // A sibling module that happens to share an adapter's name.
    assert_eq!(
        violations(&["transaction", "update"], "use super::git;"),
        Vec::<String>::new()
    );
}
