use super::collector::Collector;
use super::tokens::budget;
use super::*;
use syn::visit::Visit;

#[test]
fn use_trees_expand_with_aliases_globs_and_self() {
    let facts = parse(
            "use crate::a::{self, b::C as D, e::*};\npub use super::f;\nuse ::ext::g as _;\nextern crate core_x as cx;\n",
        )
        .expect("parse");
    let uses: Vec<_> = facts
        .root
        .uses
        .iter()
        .map(|u| {
            (
                u.segments.join("::"),
                u.named().map(str::to_owned),
                u.is_glob(),
                u.is_public(),
                u.line,
            )
        })
        .collect();
    assert_eq!(
        uses,
        vec![
            (
                "crate::a".to_string(),
                Some("a".to_string()),
                false,
                false,
                1
            ),
            (
                "crate::a::b::C".to_string(),
                Some("D".to_string()),
                false,
                false,
                1
            ),
            ("crate::a::e".to_string(), None, true, false, 1),
            (
                "super::f".to_string(),
                Some("f".to_string()),
                false,
                true,
                2
            ),
            ("ext::g".to_string(), None, false, false, 3),
            (
                "core_x".to_string(),
                Some("cx".to_string()),
                false,
                false,
                4
            ),
        ]
    );
    assert!(facts.root.uses[4].leading_colon && facts.root.uses[5].leading_colon);
}

#[test]
fn macro_bodies_give_paths_but_strings_and_comments_do_not() {
    let facts = parse(
            "fn f() {\n    json!({ \"k\": crate::util::clamp(1), \"s\": \"crate::no::path\" });\n    // crate::nor::this\n    m!(::abs::x, $crate::y::z);\n}\n",
        )
        .expect("parse");
    let paths: Vec<_> = facts
        .root
        .paths
        .iter()
        .map(|p| (p.segments.join("::"), p.leading_colon, p.line))
        .collect();
    assert_eq!(
        paths,
        vec![
            ("crate::util::clamp".to_string(), false, 2),
            ("abs::x".to_string(), true, 4),
            ("crate::y::z".to_string(), false, 4),
        ]
    );
    assert!(facts.root.items.contains("f"));
}

#[test]
fn items_in_blocks_are_local_and_inline_modules_nest() {
    let facts = parse(
            "pub struct S;\nfn g() { struct Local; }\n#[cfg(test)]\nmod tests { use super::S; fn t() {} }\n#[path = \"x/y.rs\"]\nmod z;\n",
        )
        .expect("parse");
    assert_eq!(
        facts.root.items,
        BTreeSet::from(["S".to_string(), "g".to_string()])
    );
    let tests = &facts.root.mods[0];
    assert!(tests.test);
    let inner = facts.root.nested(&["tests".to_string()]).expect("inline");
    assert!(inner.items.contains("t"));
    assert!(inner.uses[0].test);
    assert_eq!(facts.root.mods[1].path_attr.as_deref(), Some("x/y.rs"));
    assert_eq!(facts.root.mods[1].line, 6);
}

#[test]
fn a_file_syn_refuses_falls_back_to_tokens() {
    let facts = parse("mod a;\nfn f() { crate::b::c( }\n").expect_err("unbalanced");
    assert!(!facts.is_empty());
    let facts =
        parse("mod a;\nfn f() -> impl use<'a> + ?? { crate::b::c() }\n").expect("token fallback");
    assert!(facts.token_fallback);
    assert_eq!(facts.root.mods[0].name, "a");
    assert_eq!(facts.root.paths[0].segments.join("::"), "crate::b::c");
}

/// Read `text` as [`parse`] does, with the most tokens any `syn` call
/// got.
fn read_counting(text: &str) -> (FileFacts, usize) {
    let text = text.to_string();
    // On a thread with the parser thread's stack, as `resolve` reads.
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            let tokens: Vec<TokenTree> = TokenStream::from_str(source_text(&text))
                .expect("lexes")
                .into_iter()
                .collect();
            let mut reader = Reader::default();
            reader.read(&tokens, Body::Module);
            let largest = reader.largest;
            let facts = FileFacts {
                root: reader.collector.finish(),
                token_fallback: reader.fallback,
            };
            (facts, largest)
        })
        .expect("a parser thread")
        .join()
        .expect("no panic")
}

fn joined(count: usize, piece: impl Fn(usize) -> String) -> String {
    (0..count).map(piece).collect()
}

#[test]
fn a_file_past_the_budget_is_read_in_pieces_with_every_fact() {
    let statements = joined(400, |i| format!("let v{i} = w.f({i});\n"));
    let text = format!(
        "{docs}use crate::a::A;\n\
             pub struct Big {{ {fields} last: crate::x::T }}\n\
             pub enum E {{ {variants} Last(crate::y::U) }}\n\
             impl Big {{ pub fn m(&self) {{ {statements} crate::m::last(); }} }}\n\
             mod inner {{\n    pub fn f() {{ {statements} super::g(); }}\n    #[cfg(test)]\n    mod tests {{\n        #[test]\n        fn t() {{ {statements} crate::t::only(); }}\n    }}\n}}\n\
             const TABLE: &[(&str, u8)] = &[{table}];\n\
             fn guards(x: u8) -> u8 {{ match x {{ {arms} _ => Local::one() }} }}\n",
        docs = joined(300, |i| format!("//! doc line {i}\n")),
        fields = joined(300, |i| format!("f{i}: u8, ")),
        variants = joined(300, |i| format!("V{i}, ")),
        table = joined(400, |i| format!("(\"k{i}\", {i}), ")),
        arms = joined(300, |i| format!("v if v < {i} => {i}, ")),
    );
    let (facts, largest) = read_counting(&text);
    assert!(largest <= MAX_SYN_TOKENS + WRAPPER_TOKENS, "{largest}");
    assert!(!facts.token_fallback);
    let root = &facts.root;
    for name in ["Big", "E", "guards", "TABLE"] {
        assert!(root.items.contains(name), "{name}: {:?}", root.items);
    }
    let paths: Vec<(String, bool)> = root
        .paths
        .iter()
        .map(|p| (p.segments.join("::"), p.test))
        .collect();
    for path in ["crate::x::T", "crate::y::U", "crate::m::last", "Local::one"] {
        assert!(
            paths.contains(&(path.to_string(), false)),
            "{path}: {paths:?}"
        );
    }
    assert_eq!(root.uses[0].segments.join("::"), "crate::a::A");
    assert!(root.local_refs.contains_key("w"));
    let inner = root.nested(&["inner".to_string()]).expect("inline module");
    assert!(inner.items.contains("f"));
    assert!(
        inner
            .paths
            .iter()
            .any(|p| p.segments.join("::") == "super::g")
    );
    assert!(root.mods[0].inline.is_some() && !root.mods[0].test);
    let tests = inner.nested(&["tests".to_string()]).expect("nested module");
    assert!(inner.mods[0].test);
    assert!(tests.items.contains("t"));
    assert!(
        tests
            .paths
            .iter()
            .any(|p| p.segments.join("::") == "crate::t::only" && p.test)
    );
}

#[test]
fn no_syn_call_gets_more_than_the_budget() {
    let body = |unit: &str, count: usize, end: &str| {
        format!(
            "fn f(c: bool, y: u8) {{ let _ = {}{end}; }}\n",
            unit.repeat(count)
        )
    };
    for text in [
        body("&", 6_000, "c"),
        body("!", 6_000, "c"),
        body("|a,b| ", 6_000, "1"),
        body("#[a] |a,b| ", 6_000, "1"),
        body("|S{x},b| ", 6_000, "1"),
        body("|const{0},b| ", 6_000, "1"),
        body("", 1, &format!("x{}", "::<{0},B> = x".repeat(12_000))),
        body("", 1, &format!("x{}", "::<A,B> = x".repeat(12_000))),
        format!("type T = {}u8;\n", "for<'a,'b> fn() -> ".repeat(3_000)),
        format!("type T = {}u8;\n", "&".repeat(6_000)),
        body("y", 1, &".f(1, 2)".repeat(12_000)),
        body("if c { 1 }", 1, &" else if c { 2 }".repeat(6_000)),
        body("{ 1 }", 1, &" + { 1 }".repeat(6_000)),
        format!("{}fn f() {{}}\n", "#[doc = \"x\"] #[a(b)] ".repeat(3_000)),
        format!("{}mod m {{}}\n", "#[a::b] ".repeat(6_000)),
        format!(
            "fn f(c: char) -> u8 {{ match c {{ 'a'{} => 1, _ => 0 }} }}\n",
            " | 'b'".repeat(6_000)
        ),
        format!(
            "fn f(c: &&u8) -> u8 {{ match c {{ {}x | y => 1 }} }}\n",
            "&".repeat(6_000)
        ),
        format!("extern \"C\" {{ {} }}\n", "fn c(x: u8);".repeat(3_000)),
    ] {
        let (_, largest) = read_counting(&text);
        assert!(
            largest <= MAX_SYN_TOKENS + WRAPPER_TOKENS,
            "{largest}: {}",
            &text[..60]
        );
    }
}

#[test]
fn a_macro_calls_body_counts_once_and_other_groups_in_full() {
    let count = |text: &str| {
        let tokens: Vec<TokenTree> = TokenStream::from_str(text)
            .expect("lexes")
            .into_iter()
            .collect();
        budget(&tokens)
    };
    let items = "1, ".repeat(2_000);
    assert_eq!(count(&format!("vec![{items}]")), 3);
    assert_eq!(count(&format!("macro_rules! m {{ {items} }}")), 4);
    assert!(count(&format!("if !({items}) {{}}")) > 4_000);
    assert!(count(&format!("x != ({items})")) > 4_000);
    assert!(count(&format!("[{items}]")) > 4_000);
    // A label or lifetime before `!` names no macro.
    assert!(count(&format!("break 'a !({items})")) > 4_000);
    assert!(count(&format!("break 'macro_rules !m({items})")) > 4_000);
}

#[test]
fn a_const_cut_into_segments_keeps_its_name_and_its_test_scope() {
    let chain = joined(100, |_| " && crate::target::hit()".to_owned());
    for (text, test) in [
        (
            format!("const A: bool = crate::target::hit(){chain};\nfn f() {{}}\n"),
            false,
        ),
        (
            format!("#[cfg(test)]\nconst A: bool = crate::target::hit(){chain};\nfn f() {{}}\n"),
            true,
        ),
        (
            format!("pub static A: bool = crate::target::hit(){chain};\n"),
            false,
        ),
    ] {
        let (facts, largest) = read_counting(&text);
        assert!(largest <= MAX_SYN_TOKENS + WRAPPER_TOKENS, "{largest}");
        assert!(facts.token_fallback, "{text:.40}");
        assert!(facts.root.items.contains("A"), "{:?}", facts.root.items);
        assert_eq!(facts.root.paths.len(), 101, "{text:.40}");
        assert!(
            facts
                .root
                .paths
                .iter()
                .all(|path| path.test == test && path.segments.join("::") == "crate::target::hit"),
            "{text:.40}"
        );
    }
}

/// The facts of a whole-file parse that empties no macro body: the
/// oracle the reader must match on valid code. Test only.
fn whole_file(text: &str) -> ModuleFacts {
    let text = text.to_string();
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            let file = syn::parse_file(&text).expect("valid Rust");
            let mut collector = Collector::default();
            for item in &file.items {
                collector.visit_item(item);
            }
            collector.finish()
        })
        .expect("a parser thread")
        .join()
        .expect("no panic")
}

#[test]
fn macro_calls_the_visitor_never_reads_are_no_fallback() {
    // Macro calls in attributes the reader does not visit (a file's,
    // a module's or a `use`'s, an attribute list's tokens), in visited
    // ones, and nested in a keyword-named macro's body: the facts of a
    // whole-file parse that empties nothing, and no token walk.
    for text in [
        "#![doc = include_str!(\"../README.md\")]\npub mod target;\nmod probe;\n",
        "#[doc = include_str!(\"x.md\")]\npub mod m;\n",
        "#[doc = include_str!(\"x.md\")]\npub mod m { pub fn f() { crate::a::b(); } }\n",
        "#[doc = include_str!(\"x.md\")]\npub use crate::a::b;\n",
        "#[doc = concat!(\"x\", \"y\")]\nextern crate alloc;\n",
        "#[cfg_attr(docsrs, doc = concat!(\"a\", \"b\"))]\npub fn f() {}\n",
        "#[case(datetime!(2020-01-01 x::y))]\nfn t() {}\n",
        "#[doc = include_str!(\"x.md\")]\npub fn f() { crate::a::b(); }\n",
        "fn f() -> Result<(), E> {\n    try!(g(format!(\"{}\", x::y)));\n    Ok(())\n}\n",
        "fn f() { r#try!(g(vec![x::y(), m!(z::w)])); }\n",
    ] {
        let (facts, _) = read_counting(text);
        assert!(!facts.token_fallback, "{text}");
        assert_eq!(facts.root, whole_file(text), "{text}");
    }
    let (facts, _) = read_counting(
        "fn f() -> Result<(), E> {\n    try!(g(format!(\"{}\", x::y)));\n    Ok(())\n}\n",
    );
    assert!(
        facts
            .root
            .paths
            .iter()
            .any(|path| path.segments.join("::") == "x::y"),
        "{:?}",
        facts.root.paths
    );
}

#[test]
fn a_const_in_a_body_cut_into_segments_keeps_its_type_paths() {
    let chain = joined(300, |i| format!(" && y::f{i}()"));
    for text in [
        format!("fn f() {{ const A: crate::target::T = y::g(){chain}; }}\n"),
        format!(
            "struct S;\nimpl S {{ fn m() {{ static B: crate::target::T = y::g(){chain}; }} }}\n"
        ),
        format!("fn f() {{ let c = || {{ const C: crate::target::T = y::g(){chain}; }}; }}\n"),
    ] {
        let (facts, largest) = read_counting(&text);
        assert!(largest <= MAX_SYN_TOKENS + WRAPPER_TOKENS, "{largest}");
        assert!(facts.token_fallback, "{text:.60}");
        let found: BTreeSet<String> = facts
            .root
            .paths
            .iter()
            .map(|path| path.segments.join("::"))
            .collect();
        for path in whole_file(&text).paths {
            assert!(
                found.contains(&path.segments.join("::")),
                "{path:?} in {text:.60}"
            );
        }
        assert!(found.contains("crate::target::T"), "{found:?}");
    }
}

#[test]
fn a_macro_body_is_read_from_the_original_tokens() {
    // `syn` gets each macro's body emptied; the facts come from the
    // tokens that were taken out.
    let facts = parse(
        "fn f() { m!(crate::a::b(), include!(\"x.rs\")); }\n\
             n! { crate::c::d }\n\
             include!(\"y.rs\");\n",
    )
    .expect("parses");
    assert!(!facts.token_fallback);
    let paths: Vec<String> = facts
        .root
        .paths
        .iter()
        .map(|path| path.segments.join("::"))
        .collect();
    assert!(paths.contains(&"crate::a::b".to_owned()), "{paths:?}");
    assert!(paths.contains(&"crate::c::d".to_owned()), "{paths:?}");
    assert!(
        facts.root.macro_items.contains("d"),
        "{:?}",
        facts.root.macro_items
    );
    let includes: Vec<&str> = facts
        .root
        .includes
        .iter()
        .map(|i| i.path.as_str())
        .collect();
    assert_eq!(includes, vec!["y.rs"]);
}

#[test]
fn a_first_line_is_a_shebang_or_an_inner_attribute() {
    assert_eq!(source_text("#!/usr/bin/env x\nfn f() {}"), "\nfn f() {}");
    assert_eq!(source_text("\u{feff}#!/bin/x \"\nfn f() {}"), "\nfn f() {}");
    assert_eq!(
        source_text(concat!("#!", "[allow(unused)]\nfn f() {}")),
        concat!("#!", "[allow(unused)]\nfn f() {}")
    );
    assert_eq!(
        source_text("#! /* c */ [a]\nfn f() {}"),
        "#! /* c */ [a]\nfn f() {}"
    );
    let facts = parse("#!/usr/bin/env x \"\nfn f() { crate::a::b(); }\n").expect("parses");
    assert_eq!(facts.root.paths[0].segments.join("::"), "crate::a::b");
    let facts = parse(concat!("#!", "[allow(unused)]\nmod m;\n")).expect("parses");
    assert_eq!(facts.root.mods[0].name, "m");
    let deep = format!(
        "fn f() {{ let _ = {}1{}; }}\n",
        "(".repeat(10_000),
        ")".repeat(10_000)
    );
    for head in ["#!/bin/x \"\n", "\u{feff}#!/bin/x \"\n", "#!/bin/x /*\n"] {
        let error = parse(&format!("{head}{deep}")).expect_err("too deep");
        assert!(error.contains("over the limit of 256"), "{error}");
    }
}

#[test]
fn brackets_are_measured_outside_comments_strings_and_chars() {
    let at_limit = format!("fn main() {}1{}", "(".repeat(255), ")".repeat(255));
    assert_eq!(bracket_depth(&at_limit), 255);
    let opens = "(".repeat(100_000);
    for hidden in [
        format!("// {opens}\nfn f() {{}}\n"),
        format!("/* /* {opens} */ {opens} */ fn f() {{}}\n"),
        format!("const A: &str = \"{opens} \\\" {opens}\";\n"),
        format!("const R: &str = r#\"{opens} \" {opens}\"#;\n"),
        format!("const B: &[u8] = br\"{opens}\";\nconst C: &[u8] = b\"{opens}\";\n"),
        format!(
            "const P: char = '(';\nconst Q: char = '\\'';\nfn f<'a>(x: &'a str) -> &'a str {{ x }}\n// {opens}\n"
        ),
    ] {
        assert!(bracket_depth(&hidden) <= 2, "{}", &hidden[..60]);
        parse(&hidden).expect("a valid file with brackets in comments and strings parses");
    }
}

#[test]
fn item_level_macro_calls_name_possible_items() {
    let facts = parse(
            "macro_rules! label { ($name:ident) => { pub struct $name; }; }\nlabel!(SessionId);\nfn f() { label!(Local); }\n",
        )
        .expect("parse");
    assert!(facts.root.items.contains("label"));
    assert!(facts.root.macro_items.contains("SessionId"));
    assert!(
        !facts.root.macro_items.contains("Local"),
        "a call in a block is local"
    );
}

#[test]
fn single_segment_names_are_kept_with_their_first_line() {
    let facts =
        parse("#[cfg(test)]\nfn t() -> Thing { Thing }\nfn f(x: Thing) {}\n").expect("parse");
    assert_eq!(facts.root.local_refs.get("Thing"), Some(&(3, false)));
}

#[test]
fn include_paths_are_literal_or_manifest_relative() {
    let facts = parse(
            "const A: &str = include_str!(\"../sql/a.sql\");\nconst B: &[u8] = include_bytes!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/tests/data/b.bin\"));\nconst C: &str = include_str!(some_macro!());\n",
        )
        .expect("parse");
    let includes: Vec<_> = facts
        .root
        .includes
        .iter()
        .map(|i| (i.path.as_str(), i.from_manifest_dir, i.line))
        .collect();
    assert_eq!(
        includes,
        vec![("../sql/a.sql", false, 1), ("tests/data/b.bin", true, 2)]
    );
}
