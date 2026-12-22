const EXCLUDED_DIRS: &[&str] = &["target", "node_modules", "vendor", ".git"];
const LOCKFILES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lockb",
    "Gemfile.lock",
    "poetry.lock",
    "composer.lock",
    "Package.resolved",
];
const TEST_DIRS: &[&str] = &["tests", "test", "__tests__", "spec", "specs"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Category {
    Prod,
    Test,
    Docs,
    Config,
}

pub(crate) fn is_excluded(path: &str) -> bool {
    let mut segs = path.split('/').peekable();
    while let Some(seg) = segs.next() {
        if segs.peek().is_none() {
            return LOCKFILES.contains(&seg);
        }
        if EXCLUDED_DIRS.contains(&seg) {
            return true;
        }
    }
    false
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn extension(name: &str) -> Option<String> {
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty()).then(|| ext.to_ascii_lowercase())
}

pub(crate) fn language_by_name(path: &str) -> Option<&'static str> {
    let name = file_name(path);
    match name {
        "Dockerfile" | "Containerfile" => return Some("Dockerfile"),
        "Makefile" | "GNUmakefile" => return Some("Makefile"),
        _ => {}
    }
    let lang = match extension(name)?.as_str() {
        "rs" => "Rust",
        "swift" => "Swift",
        "ts" | "tsx" | "mts" | "cts" => "TypeScript",
        "js" | "jsx" | "mjs" | "cjs" => "JavaScript",
        "css" | "scss" | "sass" | "less" => "CSS",
        "html" | "htm" => "HTML",
        "vue" => "Vue",
        "svelte" => "Svelte",
        "sh" | "bash" | "zsh" | "fish" => "Shell",
        "py" => "Python",
        "go" => "Go",
        "rb" => "Ruby",
        "c" | "h" => "C",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" => "C++",
        "m" | "mm" => "Objective-C",
        "java" => "Java",
        "kt" | "kts" => "Kotlin",
        "lua" => "Lua",
        "sql" => "SQL",
        "nix" => "Nix",
        "toml" => "TOML",
        "json" | "jsonc" | "json5" => "JSON",
        "yaml" | "yml" => "YAML",
        "plist" | "xml" => "XML",
        "md" | "markdown" | "mdx" => "Markdown",
        _ => return None,
    };
    Some(lang)
}

pub(crate) fn needs_content(path: &str) -> bool {
    language_by_name(path).is_none() && extension(file_name(path)).is_none()
}

pub(crate) fn language_by_shebang(text: &str) -> Option<&'static str> {
    let first = text.lines().next()?.strip_prefix("#!")?;
    let mut words = first.split_whitespace();
    let mut prog = file_name(words.next()?);
    if prog == "env" {
        prog = words.find(|w| !w.starts_with('-'))?;
    }
    match prog.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.') {
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish" => Some("Shell"),
        "python" => Some("Python"),
        "node" | "deno" | "bun" => Some("JavaScript"),
        "ruby" => Some("Ruby"),
        _ => None,
    }
}

pub(crate) fn is_test_path(path: &str) -> bool {
    let mut segs: Vec<&str> = path.split('/').collect();
    let name = segs.pop().unwrap_or_default();
    if segs
        .iter()
        .any(|d| TEST_DIRS.contains(&d.to_ascii_lowercase().as_str()) || d.ends_with("Tests"))
    {
        return true;
    }
    let stem = name.split_once('.').map_or(name, |(s, _)| s);
    stem == "tests"
        || name.contains(".test.")
        || name.contains(".spec.")
        || ["_test", "_tests", "_spec", "Tests", "Test", "Spec"]
            .iter()
            .any(|suffix| stem.ends_with(suffix) && stem.len() > suffix.len())
        || (name.starts_with("test_") && extension(name).as_deref() == Some("py"))
}

pub(crate) fn category(path: &str, language: &str) -> Category {
    match language {
        "Markdown" => Category::Docs,
        "TOML" | "JSON" | "YAML" | "XML" => Category::Config,
        _ if is_test_path(path) => Category::Test,
        _ => Category::Prod,
    }
}

pub(crate) fn count_loc(text: &str) -> u64 {
    let n = text.lines().filter(|l| !l.trim().is_empty()).count();
    u64::try_from(n).unwrap_or(u64::MAX)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Code,
    Block(u32),
    Str,
    Raw(usize),
}

#[derive(Debug, Clone, Copy)]
enum Token {
    Open,
    Close,
    Semi,
}

#[derive(Default)]
struct Scanner {
    mode: Mode,
    depth: u64,
    nest: u64,
}

fn is_ident(c: Option<char>) -> bool {
    c.is_some_and(|c| c.is_alphanumeric() || c == '_')
}

impl Scanner {
    fn scan(&mut self, line: &str, on: &mut impl FnMut(Token, u64)) {
        let chars: Vec<char> = line.chars().collect();
        let at = |i: usize| chars.get(i).copied();
        let mut i = 0;
        while let Some(c) = at(i) {
            i = match self.mode {
                Mode::Code => self.code(&chars, i, on),
                Mode::Block(n) => {
                    if c == '*' && at(i + 1) == Some('/') {
                        self.mode = if n <= 1 { Mode::Code } else { Mode::Block(n - 1) };
                        i + 2
                    } else if c == '/' && at(i + 1) == Some('*') {
                        self.mode = Mode::Block(n + 1);
                        i + 2
                    } else {
                        i + 1
                    }
                }
                Mode::Str => match c {
                    '\\' => i + 2,
                    '"' => {
                        self.mode = Mode::Code;
                        i + 1
                    }
                    _ => i + 1,
                },
                Mode::Raw(h) => {
                    if c == '"' && (1..=h).all(|k| at(i + k) == Some('#')) {
                        self.mode = Mode::Code;
                        i + 1 + h
                    } else {
                        i + 1
                    }
                }
            };
        }
    }

    fn code(&mut self, chars: &[char], i: usize, on: &mut impl FnMut(Token, u64)) -> usize {
        let at = |k: usize| chars.get(k).copied();
        let prev = i.checked_sub(1).and_then(at);
        match at(i) {
            Some('/') if at(i + 1) == Some('/') => usize::MAX,
            Some('/') if at(i + 1) == Some('*') => {
                self.mode = Mode::Block(1);
                i + 2
            }
            Some('"') => {
                self.mode = Mode::Str;
                i + 1
            }
            Some('r') if !is_ident(prev) || prev == Some('b') => {
                let hashes = chars
                    .get(i + 1..)
                    .map_or(0, |rest| rest.iter().take_while(|c| **c == '#').count());
                if at(i + 1 + hashes) == Some('"') {
                    self.mode = Mode::Raw(hashes);
                    i + 2 + hashes
                } else {
                    i + 1
                }
            }
            Some('\'') => Self::char_literal(chars, i),
            Some('{') => {
                self.depth = self.depth.saturating_add(1);
                on(Token::Open, self.depth);
                i + 1
            }
            Some('}') => {
                self.depth = self.depth.saturating_sub(1);
                on(Token::Close, self.depth);
                i + 1
            }
            Some('(' | '[') => {
                self.nest = self.nest.saturating_add(1);
                i + 1
            }
            Some(')' | ']') => {
                self.nest = self.nest.saturating_sub(1);
                i + 1
            }
            Some(';') => {
                if self.nest == 0 {
                    on(Token::Semi, self.depth);
                }
                i + 1
            }
            _ => i + 1,
        }
    }

    fn char_literal(chars: &[char], i: usize) -> usize {
        let at = |k: usize| chars.get(k).copied();
        if at(i + 1) == Some('\\') {
            return chars
                .get(i + 3..)
                .and_then(|rest| rest.iter().position(|c| *c == '\''))
                .map_or(usize::MAX, |pos| i + 4 + pos);
        }
        if at(i + 2) == Some('\'') {
            return i + 3;
        }
        i + 1
    }
}

struct Region {
    base: u64,
    opened: bool,
    done: bool,
}

impl Region {
    fn feed(&mut self, token: Token, depth: u64) {
        if self.done {
            return;
        }
        match token {
            Token::Open if depth == self.base + 1 => self.opened = true,
            Token::Close if self.opened && depth == self.base => self.done = true,
            Token::Semi if !self.opened && depth == self.base => self.done = true,
            _ => {}
        }
    }
}

fn compact(line: &str) -> String {
    line.chars().filter(|c| !c.is_whitespace()).collect()
}

fn is_cfg_test(line: &str) -> bool {
    let c = compact(line);
    c.starts_with("#[cfg(test)]") || c.starts_with("#[cfg(all(test,")
}

pub(crate) fn split_rust(text: &str) -> (u64, u64) {
    if text.lines().any(|l| compact(l).starts_with("#![cfg(test)]")) {
        return (0, count_loc(text));
    }
    let mut scanner = Scanner::default();
    let mut region: Option<Region> = None;
    let (mut prod_lines, mut test_lines) = (0u64, 0u64);
    for line in text.lines() {
        if region.is_none() && scanner.mode == Mode::Code && is_cfg_test(line) {
            region = Some(Region {
                base: scanner.depth,
                opened: false,
                done: false,
            });
        }
        let in_test = region.is_some();
        scanner.scan(line, &mut |token, depth| {
            if let Some(r) = region.as_mut() {
                r.feed(token, depth);
            }
        });
        if !line.trim().is_empty() {
            if in_test {
                test_lines = test_lines.saturating_add(1);
            } else {
                prod_lines = prod_lines.saturating_add(1);
            }
        }
        if region.as_ref().is_some_and(|r| r.done) {
            region = None;
        }
    }
    (prod_lines, test_lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusions_cover_build_dirs_and_lockfiles() {
        for p in [
            "target/debug/x.rs",
            "web/node_modules/a/index.js",
            "vendor/lib.go",
            "Cargo.lock",
            "web/package-lock.json",
        ] {
            assert!(is_excluded(p), "{p}");
        }
        for p in [
            "src/target.rs",
            "crates/core/src/lib.rs",
            "docs/vendor.md",
            "Cargo.toml",
        ] {
            assert!(!is_excluded(p), "{p}");
        }
    }

    #[test]
    fn languages_by_name_and_shebang() {
        assert_eq!(language_by_name("crates/core/src/lib.rs"), Some("Rust"));
        assert_eq!(language_by_name("App/View.swift"), Some("Swift"));
        assert_eq!(language_by_name("web/a.TSX"), Some("TypeScript"));
        assert_eq!(language_by_name(".github/workflows/ci.yml"), Some("YAML"));
        assert_eq!(language_by_name("README.md"), Some("Markdown"));
        assert_eq!(language_by_name("logo.png"), None);
        assert_eq!(language_by_name(".gitignore"), None);
        assert!(needs_content(".gatekeeper/run"));
        assert!(needs_content("LICENSE"));
        assert!(!needs_content("logo.png"));
        assert_eq!(language_by_shebang("#!/bin/sh\nset -eu\n"), Some("Shell"));
        assert_eq!(language_by_shebang("#!/usr/bin/env -S python3\n"), Some("Python"));
        assert_eq!(language_by_shebang("#!/usr/bin/env node\n"), Some("JavaScript"));
        assert_eq!(language_by_shebang("MIT License\n"), None);
    }

    #[test]
    fn test_paths_and_categories() {
        for p in [
            "crates/core/tests/protection.rs",
            "web/src/__tests__/a.ts",
            "web/src/app.test.ts",
            "web/src/app.spec.js",
            "pkg/server_test.go",
            "App/AnvilUITests/LaunchTests.swift",
            "Sources/FooTests.swift",
            "tools/test_build.py",
            "crates/core/src/stats/tests.rs",
        ] {
            assert!(is_test_path(p), "{p}");
        }
        for p in [
            "crates/core/src/lib.rs",
            "src/contest.rs",
            "src/Test.swift",
            "src/testing.rs",
        ] {
            assert!(!is_test_path(p), "{p}");
        }
        assert_eq!(category("docs/a.md", "Markdown"), Category::Docs);
        assert_eq!(category("ci/tests/ratio.d/a.toml", "TOML"), Category::Config);
        assert_eq!(category("tests/it.rs", "Rust"), Category::Test);
        assert_eq!(category("Cargo.toml", "TOML"), Category::Config);
        assert_eq!(category("src/main.rs", "Rust"), Category::Prod);
    }

    #[test]
    fn rust_split_counts_cfg_test_module_as_test() {
        let src = "use a;\n\npub fn f() -> u8 {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    \
                   #[test]\n    fn t() {\n        assert_eq!(f(), 1);\n    }\n}\n";
        assert_eq!(split_rust(src), (4, 8));
    }

    #[test]
    fn rust_split_ignores_braces_in_strings_comments_and_chars() {
        let src = r##"#[cfg(test)]
mod tests {
    // a stray } in a comment
    /* and { in /* a nested */ block } */
    const S: &str = "}";
    const R: &str = r#"}"#;
    const C: char = '}';
    fn f<'a>(x: &'a str) -> &'a str { x }
}
fn prod() {}
"##;
        assert_eq!(split_rust(src), (1, 9));
    }

    #[test]
    fn rust_split_handles_semicolon_items_and_file_level_cfg() {
        let src = "#[cfg(test)]\nmod tests;\n#[cfg(test)]\nuse std::fmt;\nfn a() {}\n";
        assert_eq!(split_rust(src), (1, 4));
        let multi = "#[cfg(test)]\n#[allow(dead_code, reason = \"x; y\")]\nfn helper() {\n}\nfn b() {}\n";
        assert_eq!(split_rust(multi), (1, 4));
        assert_eq!(split_rust("#![cfg(test)]\nfn a() {}\n\nfn b() {}\n"), (0, 3));
        let array = "#[cfg(test)]\nfn fixture(buf: [u8; 4]) -> [u8; 4] {\n    buf\n}\nfn prod() {}\n";
        assert_eq!(split_rust(array), (1, 4));
        let multi_line = "#[cfg(test)]\nfn fixture(\n    buf: [u8; 4],\n) {\n    drop(buf);\n}\nfn prod() {}\n";
        assert_eq!(split_rust(multi_line), (1, 6));
        let konst = "#[cfg(test)]\nconst ZEROS: [u8; 2] = [0; 2];\nfn prod() {}\n";
        assert_eq!(split_rust(konst), (1, 2));
        assert_eq!(split_rust("// #[cfg(test)]\nfn a() {}\n"), (2, 0));
    }
}
