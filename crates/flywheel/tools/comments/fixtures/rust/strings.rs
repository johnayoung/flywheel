fn strings() {
    let a = "// not a comment";
    let b = "/* not a comment */";
    let c = "-- and # neither";
    let d = r#"raw "// still" /* inside */"#;
    let e = r##"two "# hashes // here"##;
    let f = '"';
    let g = '/';
    let h: &'static str = "http://example.com/a//b";
    let i = b"bytes // here";
    let j = '\'';
    let k = "escaped \" // quote";
    fn lt<'a>(x: &'a str) -> &'a str { x }
    let url = "https://example.com"; // a real trailing comment
    let m = 1; /* a real block */ let n = 2;
}
