use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const FIXTURE_PREFIX: &str = "crates/flywheel/tools/comments/fixtures/";

#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
enum Lang {
    Rust,
    Js,
    Css,
    Sql,
    Shell,
    Toml,
    Yaml,
    Html,
    Dockerfile,
}

const LANGS: [Lang; 9] = [
    Lang::Rust,
    Lang::Js,
    Lang::Css,
    Lang::Sql,
    Lang::Shell,
    Lang::Toml,
    Lang::Yaml,
    Lang::Html,
    Lang::Dockerfile,
];

impl Lang {
    fn name(self) -> &'static str {
        match self {
            Lang::Rust => "rust",
            Lang::Js => "js",
            Lang::Css => "css",
            Lang::Sql => "sql",
            Lang::Shell => "shell",
            Lang::Toml => "toml",
            Lang::Yaml => "yaml",
            Lang::Html => "html",
            Lang::Dockerfile => "dockerfile",
        }
    }
}

fn lang_of(path: &str) -> Option<Lang> {
    let base = path.rsplit('/').next().unwrap_or(path);
    if base == "Dockerfile" {
        return Some(Lang::Dockerfile);
    }
    let ext = base.rsplit_once('.')?.1;
    match ext {
        "rs" => Some(Lang::Rust),
        "js" | "mjs" => Some(Lang::Js),
        "css" => Some(Lang::Css),
        "sql" => Some(Lang::Sql),
        "sh" => Some(Lang::Shell),
        "toml" => Some(Lang::Toml),
        "yml" | "yaml" => Some(Lang::Yaml),
        "html" => Some(Lang::Html),
        _ => None,
    }
}

fn in_scope(path: &str) -> Option<Lang> {
    if path.starts_with(FIXTURE_PREFIX) || path.starts_with("crates/flywheel-hub/web/vendor/") {
        return None;
    }
    lang_of(path)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Safety,
    Shebang,
    CliHelp,
    Disallowed,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Kind::Safety => "safety",
            Kind::Shebang => "shebang",
            Kind::CliHelp => "cli-help",
            Kind::Disallowed => "disallowed",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ck {
    Line,
    Outer,
    Other,
}

#[derive(Clone, Copy, Debug)]
struct Cm {
    start: usize,
    end: usize,
    ck: Ck,
}

type Res<T> = Result<T, (usize, &'static str)>;

fn blank(m: &mut [u8], a: usize, b: usize) {
    for x in &mut m[a..b] {
        if *x != b'\n' {
            *x = b' ';
        }
    }
}

fn mask(m: &mut [u8], a: usize, b: usize) {
    for x in &mut m[a..b] {
        if *x != b'\n' {
            *x = b'_';
        }
    }
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

fn utf8_len(b: u8) -> usize {
    match b {
        0..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    }
}

fn skip_ws(m: &[u8], mut i: usize) -> usize {
    while i < m.len() && m[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn eol(s: &[u8], mut i: usize) -> usize {
    while i < s.len() && s[i] != b'\n' {
        i += 1;
    }
    i
}

fn doc_attr(s: &[u8], i: usize) -> Option<(usize, bool)> {
    let n = s.len();
    let mut j = skip_ws(s, i + 1);
    let mut outer = true;
    if j < n && s[j] == b'!' {
        outer = false;
        j = skip_ws(s, j + 1);
    }
    if j >= n || s[j] != b'[' {
        return None;
    }
    j = skip_ws(s, j + 1);
    if s[j..].starts_with(b"cfg_attr") {
        return cfg_attr_doc(s, j).map(|end| (end, false));
    }
    if !s[j..].starts_with(b"doc") {
        return None;
    }
    j = skip_ws(s, j + 3);
    if j >= n || s[j] != b'=' {
        return None;
    }
    let mut depth = 1usize;
    j += 1;
    while j < n {
        match s[j] {
            b'"' => {
                j += 1;
                while j < n && s[j] != b'"' {
                    if s[j] == b'\\' {
                        j += 1;
                    }
                    j += 1;
                }
            }
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some((j + 1, outer));
                }
            }
            _ => {}
        }
        j += 1;
    }
    None
}

fn cfg_attr_doc(s: &[u8], from: usize) -> Option<usize> {
    let n = s.len();
    let mut depth = 1usize;
    let mut found = false;
    let mut j = from;
    while j < n {
        match s[j] {
            b'"' => {
                j += 1;
                while j < n && s[j] != b'"' {
                    if s[j] == b'\\' {
                        j += 1;
                    }
                    j += 1;
                }
                j += 1;
            }
            b'[' => {
                depth += 1;
                j += 1;
            }
            b']' => {
                depth -= 1;
                j += 1;
                if depth == 0 {
                    return found.then_some(j);
                }
            }
            c if is_ident(c) => {
                let st = j;
                while j < n && is_ident(s[j]) {
                    j += 1;
                }
                if &s[st..j] == b"doc" {
                    let k = skip_ws(s, j);
                    if k < n && s[k] == b'=' && s.get(k + 1) != Some(&b'=') {
                        found = true;
                    }
                }
            }
            _ => j += 1,
        }
    }
    None
}

struct RustScan {
    comments: Vec<Cm>,
    masked: Vec<u8>,
}

fn scan_rust(s: &[u8]) -> Res<RustScan> {
    let n = s.len();
    let mut m = s.to_vec();
    let mut cs = Vec::new();
    let mut i = 0;
    while i < n {
        let c = s[i];
        if c == b'/' && i + 1 < n && s[i + 1] == b'/' {
            let j = eol(s, i);
            let t = &s[i..j];
            let ck = if t.starts_with(b"//!") {
                Ck::Other
            } else if t.starts_with(b"///") && !t.starts_with(b"////") {
                Ck::Outer
            } else {
                Ck::Line
            };
            blank(&mut m, i, j);
            cs.push(Cm {
                start: i,
                end: j,
                ck,
            });
            i = j;
        } else if c == b'/' && i + 1 < n && s[i + 1] == b'*' {
            let mut depth = 1;
            let mut j = i + 2;
            while j < n && depth > 0 {
                if s[j] == b'/' && j + 1 < n && s[j + 1] == b'*' {
                    depth += 1;
                    j += 2;
                } else if s[j] == b'*' && j + 1 < n && s[j + 1] == b'/' {
                    depth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            if depth > 0 {
                return Err((i, "unterminated block comment"));
            }
            blank(&mut m, i, j);
            cs.push(Cm {
                start: i,
                end: j,
                ck: Ck::Other,
            });
            i = j;
        } else if c == b'"' {
            let mut j = i + 1;
            loop {
                if j >= n {
                    return Err((i, "unterminated string"));
                }
                match s[j] {
                    b'\\' => j += 2,
                    b'"' => break,
                    _ => j += 1,
                }
            }
            mask(&mut m, i + 1, j);
            i = j + 1;
        } else if c == b'\'' {
            if i + 1 < n && s[i + 1] == b'\\' {
                let mut j = i + 3;
                while j < n && s[j] != b'\'' {
                    j += 1;
                }
                if j >= n {
                    return Err((i, "unterminated char literal"));
                }
                mask(&mut m, i + 1, j);
                i = j + 1;
            } else if i + 1 < n {
                let l = utf8_len(s[i + 1]);
                if s[i + 1] != b'\'' && i + 1 + l < n && s[i + 1 + l] == b'\'' {
                    mask(&mut m, i + 1, i + 1 + l);
                    i += 2 + l;
                } else {
                    i += 1;
                }
            } else {
                i += 1;
            }
        } else if c == b'#' {
            if let Some((end, outer)) = doc_attr(s, i) {
                blank(&mut m, i, end);
                cs.push(Cm {
                    start: i,
                    end,
                    ck: if outer { Ck::Outer } else { Ck::Other },
                });
                i = end;
            } else {
                i += 1;
            }
        } else if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            let mut j = i;
            while j < n && is_ident(s[j]) {
                j += 1;
            }
            let id = &s[i..j];
            let raw = (id == b"r" || id == b"br" || id == b"cr")
                && j < n
                && (s[j] == b'"' || s[j] == b'#');
            if raw {
                let mut h = 0;
                let mut k = j;
                while k < n && s[k] == b'#' {
                    h += 1;
                    k += 1;
                }
                if k < n && s[k] == b'"' {
                    let mut e = k + 1;
                    let mut found = None;
                    while e < n {
                        if s[e] == b'"' && e + h < n && s[e + 1..=e + h].iter().all(|&b| b == b'#')
                        {
                            found = Some(e);
                            break;
                        }
                        e += 1;
                    }
                    match found {
                        Some(e) => {
                            mask(&mut m, k + 1, e);
                            i = e + h + 1;
                        }
                        None => return Err((i, "unterminated raw string")),
                    }
                    continue;
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    Ok(RustScan {
        comments: cs,
        masked: m,
    })
}

fn parse_attr(m: &[u8], i: usize) -> Option<(usize, usize, usize)> {
    let n = m.len();
    let mut j = skip_ws(m, i + 1);
    if j < n && m[j] == b'!' {
        j = skip_ws(m, j + 1);
    }
    if j >= n || m[j] != b'[' {
        return None;
    }
    let close = match_close(m, j)?;
    Some((j + 1, close, close + 1))
}

fn match_close(m: &[u8], open: usize) -> Option<usize> {
    let (o, c) = match m[open] {
        b'[' => (b'[', b']'),
        b'{' => (b'{', b'}'),
        b'(' => (b'(', b')'),
        _ => return None,
    };
    let mut depth = 0usize;
    for (k, &b) in m.iter().enumerate().skip(open) {
        if b == o {
            depth += 1;
        } else if b == c {
            depth -= 1;
            if depth == 0 {
                return Some(k);
            }
        }
    }
    None
}

fn words(b: &[u8]) -> impl Iterator<Item = &[u8]> {
    b.split(|&x| !is_ident(x)).filter(|w| !w.is_empty())
}

fn clap_regions(m: &[u8]) -> Vec<(usize, usize)> {
    let n = m.len();
    let mut out = Vec::new();
    let mut i = 0;
    while i < n {
        if m[i] != b'#' {
            i += 1;
            continue;
        }
        let Some((bs, be, aend)) = parse_attr(m, i) else {
            i += 1;
            continue;
        };
        let body = &m[bs..be];
        let t = &body[skip_ws(body, 0)..];
        let derive = t.starts_with(b"derive") && {
            let k = skip_ws(t, 6);
            k < t.len() && t[k] == b'('
        };
        let clap = derive
            && words(body).any(|w| matches!(w, b"Parser" | b"Subcommand" | b"Args" | b"ValueEnum"));
        if clap {
            let mut st = i;
            loop {
                let mut p = st;
                while p > 0 && m[p - 1].is_ascii_whitespace() {
                    p -= 1;
                }
                if p == 0 || m[p - 1] != b']' {
                    break;
                }
                let mut depth = 0usize;
                let mut q = p - 1;
                loop {
                    if m[q] == b']' {
                        depth += 1;
                    } else if m[q] == b'[' {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    if q == 0 {
                        break;
                    }
                    q -= 1;
                }
                if depth != 0 {
                    break;
                }
                let mut h = q;
                while h > 0 && m[h - 1].is_ascii_whitespace() {
                    h -= 1;
                }
                if h > 0 && m[h - 1] == b'!' {
                    h -= 1;
                }
                if h > 0 && m[h - 1] == b'#' {
                    st = h - 1;
                } else {
                    break;
                }
            }
            let mut j = skip_ws(m, aend);
            while j < n && m[j] == b'#' {
                match parse_attr(m, j) {
                    Some((_, _, e)) => j = skip_ws(m, e),
                    None => break,
                }
            }
            let mut k = j;
            while k < n && !matches!(m[k], b'{' | b';' | b'(') {
                k += 1;
            }
            let mut end = k;
            if k < n {
                match m[k] {
                    b'{' => end = match_close(m, k).unwrap_or(n - 1),
                    b'(' => {
                        let kp = match_close(m, k).unwrap_or(n - 1);
                        let mut z = kp;
                        while z < n && !matches!(m[z], b'{' | b';') {
                            z += 1;
                        }
                        end = if z < n && m[z] == b'{' {
                            match_close(m, z).unwrap_or(n - 1)
                        } else {
                            z.min(n - 1)
                        };
                    }
                    _ => {}
                }
            }
            out.push((st, end));
        }
        i = aend;
    }
    out
}

fn contains_word(b: &[u8], w: &[u8]) -> bool {
    words(b).any(|x| x == w)
}

fn safety_covers_unsafe(m: &[u8], from: usize) -> bool {
    let n = m.len();
    let mut i = skip_ws(m, from);
    while i < n && m[i] == b'#' {
        match parse_attr(m, i) {
            Some((_, _, e)) => i = skip_ws(m, e),
            None => break,
        }
    }
    if i >= n {
        return false;
    }
    let start = i;
    let first = words(&m[i..(i + 16).min(n)]).next().unwrap_or(b"");
    let is_let = first == b"let";
    let mut generic = false;
    let item_like = matches!(
        first,
        b"fn"
            | b"impl"
            | b"struct"
            | b"enum"
            | b"trait"
            | b"type"
            | b"mod"
            | b"static"
            | b"const"
            | b"pub"
            | b"unsafe"
            | b"extern"
            | b"async"
    );
    let mut depth = 0usize;
    let mut j = i;
    while j < n {
        match m[j] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            }
            b'}' => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
                if depth == 0 {
                    let k = skip_ws(m, j + 1);
                    let cont = k < n
                        && (m[k] == b'.'
                            || m[k] == b'?'
                            || (m[k..].starts_with(b"else")
                                && !m.get(k + 4).is_some_and(|&b| is_ident(b))));
                    if !cont {
                        j += 1;
                        break;
                    }
                }
            }
            b';' if depth == 0 => {
                j += 1;
                break;
            }
            b'<' | b'|' if depth == 0 => generic = true,
            b',' if depth == 0 && !item_like && !is_let && !generic => break,
            _ => {}
        }
        j += 1;
    }
    contains_word(&m[start..j.min(n)], b"unsafe")
}

fn scan_js(s: &[u8]) -> Res<Vec<Cm>> {
    #[derive(Clone, Copy)]
    enum Cx {
        Tpl,
        Expr(usize),
    }
    let n = s.len();
    let mut cs = Vec::new();
    let mut st: Vec<Cx> = Vec::new();
    let mut i = 0;
    let mut re_ok = true;
    let mut parens: Vec<bool> = Vec::new();
    let mut last_kw = false;
    if s.starts_with(b"#!") {
        let j = eol(s, 0);
        cs.push(Cm {
            start: 0,
            end: j,
            ck: Ck::Other,
        });
        i = j;
    }
    while i < n {
        if let Some(Cx::Tpl) = st.last() {
            match s[i] {
                b'\\' => i += 2,
                b'`' => {
                    st.pop();
                    i += 1;
                    re_ok = false;
                }
                b'$' if s.get(i + 1) == Some(&b'{') => {
                    st.push(Cx::Expr(0));
                    i += 2;
                    re_ok = true;
                }
                _ => i += 1,
            }
            continue;
        }
        let c = s[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'/' && s.get(i + 1) == Some(&b'/') {
            let j = eol(s, i);
            cs.push(Cm {
                start: i,
                end: j,
                ck: Ck::Other,
            });
            i = j;
        } else if c == b'/' && s.get(i + 1) == Some(&b'*') {
            let mut j = i + 2;
            while j + 1 < n && !(s[j] == b'*' && s[j + 1] == b'/') {
                j += 1;
            }
            if j + 1 >= n {
                return Err((i, "unterminated block comment"));
            }
            j += 2;
            cs.push(Cm {
                start: i,
                end: j,
                ck: Ck::Other,
            });
            i = j;
        } else if c == b'/' {
            let mut done = false;
            if re_ok {
                let mut j = i + 1;
                let mut class = false;
                while j < n && s[j] != b'\n' {
                    match s[j] {
                        b'\\' => j += 1,
                        b'[' => class = true,
                        b']' => class = false,
                        b'/' if !class => {
                            done = true;
                            break;
                        }
                        _ => {}
                    }
                    j += 1;
                }
                if done {
                    j += 1;
                    while j < n && s[j].is_ascii_alphabetic() {
                        j += 1;
                    }
                    i = j;
                    re_ok = false;
                }
            }
            if !done {
                i += 1;
                re_ok = true;
            }
        } else if c == b'"' || c == b'\'' {
            let mut j = i + 1;
            loop {
                if j >= n || s[j] == b'\n' {
                    return Err((i, "unterminated string"));
                }
                if s[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if s[j] == c {
                    break;
                }
                j += 1;
            }
            i = j + 1;
            re_ok = false;
        } else if c == b'`' {
            st.push(Cx::Tpl);
            i += 1;
        } else if c == b'{' {
            if let Some(Cx::Expr(d)) = st.last_mut() {
                *d += 1;
            }
            i += 1;
            re_ok = true;
        } else if c == b'}' {
            if let Some(Cx::Expr(d)) = st.last_mut() {
                if *d == 0 {
                    st.pop();
                    i += 1;
                    continue;
                }
                *d -= 1;
            }
            i += 1;
            re_ok = false;
        } else if c.is_ascii_alphabetic() || c == b'_' || c == b'$' || c >= 0x80 {
            let mut j = i;
            while j < n && (is_ident(s[j]) || s[j] == b'$') {
                j += 1;
            }
            last_kw = matches!(&s[i..j], b"if" | b"while" | b"for" | b"with");
            re_ok = matches!(
                &s[i..j],
                b"return"
                    | b"typeof"
                    | b"instanceof"
                    | b"in"
                    | b"of"
                    | b"new"
                    | b"delete"
                    | b"void"
                    | b"throw"
                    | b"case"
                    | b"do"
                    | b"else"
                    | b"yield"
                    | b"await"
            );
            i = j;
        } else if c.is_ascii_digit() {
            let mut j = i;
            while j < n && (is_ident(s[j]) || s[j] == b'.') {
                j += 1;
            }
            i = j;
            re_ok = false;
        } else if c == b'(' {
            parens.push(last_kw);
            last_kw = false;
            i += 1;
            re_ok = true;
        } else if c == b')' {
            re_ok = parens.pop().unwrap_or(false);
            i += 1;
        } else if c == b']' {
            i += 1;
            re_ok = false;
        } else if (c == b'+' || c == b'-') && s.get(i + 1) == Some(&c) {
            i += 2;
        } else {
            i += 1;
            re_ok = true;
        }
    }
    if !st.is_empty() {
        return Err((n, "unterminated template literal"));
    }
    Ok(cs)
}

fn scan_css(s: &[u8]) -> Res<Vec<Cm>> {
    let n = s.len();
    let mut cs = Vec::new();
    let mut i = 0;
    while i < n {
        let c = s[i];
        if c == b'/' && s.get(i + 1) == Some(&b'*') {
            let mut j = i + 2;
            while j + 1 < n && !(s[j] == b'*' && s[j + 1] == b'/') {
                j += 1;
            }
            if j + 1 >= n {
                return Err((i, "unterminated block comment"));
            }
            j += 2;
            cs.push(Cm {
                start: i,
                end: j,
                ck: Ck::Other,
            });
            i = j;
        } else if c == b'"' || c == b'\'' {
            let mut j = i + 1;
            loop {
                if j >= n || s[j] == b'\n' {
                    return Err((i, "unterminated string"));
                }
                if s[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if s[j] == c {
                    break;
                }
                j += 1;
            }
            i = j + 1;
        } else if c == b'(' && i >= 3 && s[i - 3..i].eq_ignore_ascii_case(b"url") {
            let j = skip_ws(s, i + 1);
            if j < n && s[j] != b'"' && s[j] != b'\'' {
                let mut k = j;
                while k < n && s[k] != b')' {
                    k += 1;
                }
                if k >= n {
                    return Err((i, "unterminated url("));
                }
                i = k + 1;
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    Ok(cs)
}

fn scan_sql(s: &[u8]) -> Res<Vec<Cm>> {
    let n = s.len();
    let mut cs = Vec::new();
    let mut i = 0;
    while i < n {
        let c = s[i];
        if c == b'-' && s.get(i + 1) == Some(&b'-') {
            let j = eol(s, i);
            cs.push(Cm {
                start: i,
                end: j,
                ck: Ck::Other,
            });
            i = j;
        } else if c == b'/' && s.get(i + 1) == Some(&b'*') {
            let mut j = i + 2;
            while j + 1 < n && !(s[j] == b'*' && s[j + 1] == b'/') {
                j += 1;
            }
            if j + 1 >= n {
                return Err((i, "unterminated block comment"));
            }
            j += 2;
            cs.push(Cm {
                start: i,
                end: j,
                ck: Ck::Other,
            });
            i = j;
        } else if c == b'\'' || c == b'"' {
            let esc = c == b'\''
                && i > 0
                && (s[i - 1] == b'E' || s[i - 1] == b'e')
                && (i < 2 || !is_ident(s[i - 2]));
            let mut j = i + 1;
            loop {
                if j >= n {
                    return Err((i, "unterminated string"));
                }
                if esc && s[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if s[j] == c {
                    if s.get(j + 1) == Some(&c) {
                        j += 2;
                        continue;
                    }
                    break;
                }
                j += 1;
            }
            i = j + 1;
        } else if c == b'$' && (i == 0 || !is_ident(s[i - 1])) {
            let mut j = i + 1;
            while j < n && (s[j].is_ascii_alphanumeric() || s[j] == b'_') {
                j += 1;
            }
            if j < n && s[j] == b'$' && (j == i + 1 || !s[i + 1].is_ascii_digit()) {
                let tag = &s[i..=j];
                let mut k = j + 1;
                let mut found = None;
                while k + tag.len() <= n {
                    if &s[k..k + tag.len()] == tag {
                        found = Some(k);
                        break;
                    }
                    k += 1;
                }
                match found {
                    Some(k) => i = k + tag.len(),
                    None => return Err((i, "unterminated dollar-quoted string")),
                }
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    Ok(cs)
}

fn scan_shell(s: &[u8]) -> Res<Vec<Cm>> {
    #[derive(Clone, Copy)]
    enum Sh {
        Code,
        Dq,
        Cmd(usize),
        Param,
    }
    let n = s.len();
    let mut st = vec![Sh::Code];
    let mut cs = Vec::new();
    let mut pending: Vec<(Vec<u8>, bool)> = Vec::new();
    let mut i = 0;
    while i < n {
        let top = *st.last().unwrap();
        let c = s[i];
        let next = s.get(i + 1).copied();
        match top {
            Sh::Dq => match c {
                b'\\' => i += 2,
                b'"' => {
                    st.pop();
                    i += 1;
                }
                b'$' if next == Some(b'(') => {
                    st.push(Sh::Cmd(0));
                    i += 2;
                }
                b'$' if next == Some(b'{') => {
                    st.push(Sh::Param);
                    i += 2;
                }
                _ => i += 1,
            },
            Sh::Param => match c {
                b'\\' => i += 2,
                b'}' => {
                    st.pop();
                    i += 1;
                }
                b'"' => {
                    st.push(Sh::Dq);
                    i += 1;
                }
                b'\'' => {
                    let mut j = i + 1;
                    while j < n && s[j] != b'\'' {
                        j += 1;
                    }
                    if j >= n {
                        return Err((i, "unterminated string"));
                    }
                    i = j + 1;
                }
                b'$' if next == Some(b'(') => {
                    st.push(Sh::Cmd(0));
                    i += 2;
                }
                _ => i += 1,
            },
            Sh::Code | Sh::Cmd(_) => match c {
                b'\n' => {
                    i += 1;
                    for (delim, dash) in pending.drain(..) {
                        loop {
                            if i >= n {
                                return Err((n, "unterminated heredoc"));
                            }
                            let j = eol(s, i);
                            let mut line = &s[i..j];
                            if dash {
                                while line.first() == Some(&b'\t') {
                                    line = &line[1..];
                                }
                            }
                            let done = line == delim.as_slice();
                            i = if j < n { j + 1 } else { j };
                            if done {
                                break;
                            }
                        }
                    }
                }
                b' ' | b'\t' | b'\r' => i += 1,
                b'#' => {
                    if i == 0 || b" \t\n;&|()<>".contains(&s[i - 1]) {
                        let j = eol(s, i);
                        cs.push(Cm {
                            start: i,
                            end: j,
                            ck: Ck::Other,
                        });
                        i = j;
                    } else {
                        i += 1;
                    }
                }
                b'\\' => i += 2,
                b'\'' => {
                    let mut j = i + 1;
                    while j < n && s[j] != b'\'' {
                        j += 1;
                    }
                    if j >= n {
                        return Err((i, "unterminated string"));
                    }
                    i = j + 1;
                }
                b'"' => {
                    st.push(Sh::Dq);
                    i += 1;
                }
                b'`' => {
                    let mut j = i + 1;
                    while j < n && s[j] != b'`' {
                        if s[j] == b'\\' {
                            j += 1;
                        }
                        j += 1;
                    }
                    if j >= n {
                        return Err((i, "unterminated backtick substitution"));
                    }
                    i = j + 1;
                }
                b'$' => match next {
                    Some(b'(') if s.get(i + 2) == Some(&b'(') => {
                        let mut j = i + 2;
                        let mut depth = 0usize;
                        loop {
                            if j >= n {
                                return Err((i, "unterminated arithmetic expansion"));
                            }
                            if s[j] == b'(' {
                                depth += 1;
                            } else if s[j] == b')' {
                                depth -= 1;
                                if depth == 0 {
                                    j += 1;
                                    break;
                                }
                            }
                            j += 1;
                        }
                        i = j;
                    }
                    Some(b'(') => {
                        st.push(Sh::Cmd(0));
                        i += 2;
                    }
                    Some(b'{') => {
                        st.push(Sh::Param);
                        i += 2;
                    }
                    Some(b'\'') => {
                        let mut j = i + 2;
                        while j < n && s[j] != b'\'' {
                            if s[j] == b'\\' {
                                j += 1;
                            }
                            j += 1;
                        }
                        if j >= n {
                            return Err((i, "unterminated string"));
                        }
                        i = j + 1;
                    }
                    Some(b'\n') | None => i += 1,
                    Some(_) => i += 2,
                },
                b'(' => {
                    if let Sh::Cmd(d) = top {
                        *st.last_mut().unwrap() = Sh::Cmd(d + 1);
                    }
                    i += 1;
                }
                b')' => {
                    if let Sh::Cmd(d) = top {
                        if d == 0 {
                            st.pop();
                        } else {
                            *st.last_mut().unwrap() = Sh::Cmd(d - 1);
                        }
                    }
                    i += 1;
                }
                b'<' if next == Some(b'<') && s.get(i + 2) == Some(&b'<') => i += 3,
                b'<' if next == Some(b'<') => {
                    let mut j = i + 2;
                    let dash = s.get(j) == Some(&b'-');
                    if dash {
                        j += 1;
                    }
                    while j < n && (s[j] == b' ' || s[j] == b'\t') {
                        j += 1;
                    }
                    let mut delim = Vec::new();
                    if j < n && (s[j] == b'\'' || s[j] == b'"') {
                        let q = s[j];
                        j += 1;
                        while j < n && s[j] != q {
                            delim.push(s[j]);
                            j += 1;
                        }
                        j += 1;
                    } else {
                        while j < n && !b" \t\n;&|()<>".contains(&s[j]) {
                            if s[j] == b'\\' {
                                j += 1;
                            }
                            if j < n {
                                delim.push(s[j]);
                            }
                            j += 1;
                        }
                    }
                    if delim.is_empty() {
                        i += 2;
                    } else {
                        pending.push((delim, dash));
                        i = j.min(n);
                    }
                }
                _ => i += 1,
            },
        }
    }
    if st.len() > 1 {
        return Err((n, "unterminated quote or expansion"));
    }
    if !pending.is_empty() {
        return Err((n, "unterminated heredoc"));
    }
    Ok(cs)
}

fn scan_toml(s: &[u8]) -> Res<Vec<Cm>> {
    let n = s.len();
    let mut cs = Vec::new();
    let mut i = 0;
    while i < n {
        let c = s[i];
        if c == b'#' {
            let j = eol(s, i);
            cs.push(Cm {
                start: i,
                end: j,
                ck: Ck::Other,
            });
            i = j;
        } else if c == b'"' || c == b'\'' {
            let triple = s[i..].starts_with(&[c, c, c]);
            if triple {
                let mut j = i + 3;
                loop {
                    if j >= n {
                        return Err((i, "unterminated multi-line string"));
                    }
                    if c == b'"' && s[j] == b'\\' {
                        j += 2;
                        continue;
                    }
                    if s[j..].starts_with(&[c, c, c]) {
                        j += 3;
                        while j < n && s[j] == c {
                            j += 1;
                        }
                        break;
                    }
                    j += 1;
                }
                i = j;
            } else {
                let mut j = i + 1;
                loop {
                    if j >= n || s[j] == b'\n' {
                        return Err((i, "unterminated string"));
                    }
                    if c == b'"' && s[j] == b'\\' {
                        j += 2;
                        continue;
                    }
                    if s[j] == c {
                        break;
                    }
                    j += 1;
                }
                i = j + 1;
            }
        } else {
            i += 1;
        }
    }
    Ok(cs)
}

fn block_header(line: &[u8], code_end: usize, indent: usize) -> Option<usize> {
    let mut end = code_end;
    while end > 0 && line[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    let head = &line[..end];
    let ts = head
        .iter()
        .rposition(|b| b.is_ascii_whitespace())
        .map_or(0, |p| p + 1);
    let tok = &head[ts..];
    let ok = !tok.is_empty()
        && tok.len() <= 3
        && (tok[0] == b'|' || tok[0] == b'>')
        && tok[1..].iter().all(|b| b"+-0123456789".contains(b));
    if !ok {
        return None;
    }
    let before = &head[..ts];
    let mut bt = before.len();
    while bt > 0 && before[bt - 1].is_ascii_whitespace() {
        bt -= 1;
    }
    let before = &before[..bt];
    let only_dashes = before.iter().all(|&b| b == b'-' || b == b' ');
    if !(before.is_empty() || before.ends_with(b":") || before.ends_with(b"-")) {
        return None;
    }
    if only_dashes {
        return Some(indent);
    }
    let mut k = indent;
    while line[k..].starts_with(b"- ") {
        k += 2;
        while line.get(k) == Some(&b' ') {
            k += 1;
        }
    }
    Some(k)
}

fn scan_yaml(s: &[u8]) -> Res<Vec<Cm>> {
    let n = s.len();
    let mut cs = Vec::new();
    let mut ls = 0;
    let mut dq = false;
    let mut sq = false;
    let mut qstart = 0;
    let mut block: Option<usize> = None;
    while ls < n {
        let le = eol(s, ls);
        let line = &s[ls..le];
        let indent = line.iter().take_while(|&&b| b == b' ').count();
        let is_blank = line.iter().all(|b| b.is_ascii_whitespace());
        if let Some(base) = block {
            if is_blank || indent > base {
                ls = le + 1;
                continue;
            }
            block = None;
        }
        let mut j = 0;
        let mut cstart = None;
        let mut last_sig: Option<u8> = None;
        while j < line.len() {
            let b = line[j];
            if dq {
                if b == b'\\' {
                    j += 2;
                    continue;
                }
                if b == b'"' {
                    dq = false;
                    last_sig = Some(b'"');
                }
                j += 1;
                continue;
            }
            if sq {
                if b == b'\'' {
                    if line.get(j + 1) == Some(&b'\'') {
                        j += 2;
                        continue;
                    }
                    sq = false;
                    last_sig = Some(b'\'');
                }
                j += 1;
                continue;
            }
            if b == b'#' && (j == 0 || line[j - 1] == b' ' || line[j - 1] == b'\t') {
                cstart = Some(j);
                break;
            }
            if (b == b'"' || b == b'\'')
                && matches!(
                    last_sig,
                    None | Some(b':' | b'-' | b',' | b'[' | b'{' | b'?')
                )
            {
                if b == b'"' {
                    dq = true;
                } else {
                    sq = true;
                }
                qstart = ls + j;
                j += 1;
                continue;
            }
            if !b.is_ascii_whitespace() {
                last_sig = Some(b);
            }
            j += 1;
        }
        if let Some(c) = cstart {
            cs.push(Cm {
                start: ls + c,
                end: le,
                ck: Ck::Other,
            });
        }
        if !dq && !sq {
            block = block_header(line, cstart.unwrap_or(line.len()), indent);
        }
        ls = le + 1;
    }
    if dq || sq {
        return Err((qstart, "unterminated quoted scalar"));
    }
    Ok(cs)
}

fn scan_html(s: &[u8]) -> Res<Vec<Cm>> {
    let n = s.len();
    let mut cs = Vec::new();
    let mut i = 0;
    while i + 4 <= n {
        if &s[i..i + 4] == b"<!--" {
            let mut j = i + 4;
            while j + 3 <= n && &s[j..j + 3] != b"-->" {
                j += 1;
            }
            if j + 3 > n {
                return Err((i, "unterminated comment"));
            }
            j += 3;
            cs.push(Cm {
                start: i,
                end: j,
                ck: Ck::Other,
            });
            i = j;
        } else if s[i] == b'<' && (s[i + 1].is_ascii_alphabetic() || s[i + 1] == b'/') {
            let mut j = i + 1;
            while j < n && s[j] != b'>' {
                if s[j] == b'"' || s[j] == b'\'' {
                    let q = s[j];
                    j += 1;
                    while j < n && s[j] != q {
                        j += 1;
                    }
                }
                j += 1;
            }
            i = j + 1;
        } else {
            i += 1;
        }
    }
    Ok(cs)
}

fn scan_dockerfile(s: &[u8]) -> Res<Vec<Cm>> {
    let n = s.len();
    let mut cs = Vec::new();
    let mut ls = 0;
    while ls < n {
        let le = eol(s, ls);
        let mut k = ls;
        while k < le && (s[k] == b' ' || s[k] == b'\t') {
            k += 1;
        }
        if k < le && s[k] == b'#' {
            cs.push(Cm {
                start: k,
                end: le,
                ck: Ck::Other,
            });
        }
        ls = le + 1;
    }
    Ok(cs)
}

struct Analysis {
    comments: Vec<(usize, usize, Kind)>,
}

struct Entry {
    line: usize,
    kind: Kind,
    text: String,
}

fn line_starts(s: &[u8]) -> Vec<usize> {
    let mut v = vec![0];
    for (i, &b) in s.iter().enumerate() {
        if b == b'\n' {
            v.push(i + 1);
        }
    }
    v
}

fn line_of(ls: &[usize], pos: usize) -> usize {
    match ls.binary_search(&pos) {
        Ok(i) => i,
        Err(i) => i - 1,
    }
}

fn begins_line(s: &[u8], ls: &[usize], pos: usize) -> bool {
    let l = ls[line_of(ls, pos)];
    s[l..pos].iter().all(|&b| b == b' ' || b == b'\t')
}

fn analyze(lang: Lang, s: &[u8]) -> Res<Analysis> {
    let mut out = Vec::new();
    match lang {
        Lang::Rust => {
            let sc = scan_rust(s)?;
            let cs = &sc.comments;
            let m = &sc.masked;
            let mut kinds = vec![Kind::Disallowed; cs.len()];
            let regions = clap_regions(m);
            if !regions.is_empty() {
                for (k, c) in cs.iter().enumerate() {
                    if c.ck == Ck::Outer {
                        let q = skip_ws(m, c.end);
                        if regions.iter().any(|&(a, b)| a <= q && q <= b) {
                            kinds[k] = Kind::CliHelp;
                        }
                    }
                }
            }
            let ls = line_starts(s);
            let is_safety =
                |c: &Cm| c.ck == Ck::Line && s[c.start..c.end].starts_with(b"// SAFETY:");
            let mut k = 0;
            while k < cs.len() {
                let c = cs[k];
                if is_safety(&c) && begins_line(s, &ls, c.start) {
                    let mut e = k + 1;
                    while e < cs.len()
                        && cs[e].ck == Ck::Line
                        && !is_safety(&cs[e])
                        && begins_line(s, &ls, cs[e].start)
                        && line_of(&ls, cs[e].start) == line_of(&ls, cs[e - 1].start) + 1
                    {
                        e += 1;
                    }
                    if safety_covers_unsafe(m, cs[e - 1].end) {
                        for x in &mut kinds[k..e] {
                            *x = Kind::Safety;
                        }
                    }
                    k = e;
                } else {
                    k += 1;
                }
            }
            for (c, kd) in cs.iter().zip(kinds) {
                out.push((c.start, c.end, kd));
            }
        }
        _ => {
            let cs = match lang {
                Lang::Js => scan_js(s)?,
                Lang::Css => scan_css(s)?,
                Lang::Sql => scan_sql(s)?,
                Lang::Shell => scan_shell(s)?,
                Lang::Toml => scan_toml(s)?,
                Lang::Yaml => scan_yaml(s)?,
                Lang::Html => scan_html(s)?,
                Lang::Dockerfile => scan_dockerfile(s)?,
                Lang::Rust => unreachable!(),
            };
            for c in cs {
                let shebang = c.start == 0
                    && s[c.start..c.end].starts_with(b"#!")
                    && matches!(lang, Lang::Shell | Lang::Js);
                out.push((
                    c.start,
                    c.end,
                    if shebang {
                        Kind::Shebang
                    } else {
                        Kind::Disallowed
                    },
                ));
            }
        }
    }
    Ok(Analysis { comments: out })
}

fn entries(s: &[u8], a: &Analysis) -> Vec<Entry> {
    let ls = line_starts(s);
    let mut map: BTreeMap<usize, (Kind, String)> = BTreeMap::new();
    for &(start, end, kind) in &a.comments {
        let l1 = line_of(&ls, start);
        let l2 = line_of(&ls, end.saturating_sub(1).max(start));
        for l in l1..=l2 {
            let a0 = start.max(ls[l]);
            let mut b0 = end.min(if l + 1 < ls.len() { ls[l + 1] } else { s.len() });
            while b0 > a0 && (s[b0 - 1] == b'\n' || s[b0 - 1] == b'\r') {
                b0 -= 1;
            }
            let text = String::from_utf8_lossy(&s[a0..b0]).trim().to_string();
            match map.get_mut(&l) {
                Some(e) => {
                    if e.0 != Kind::Disallowed && kind == Kind::Disallowed {
                        *e = (kind, text);
                    }
                }
                None => {
                    map.insert(l, (kind, text));
                }
            }
        }
    }
    map.into_iter()
        .map(|(l, (kind, text))| Entry {
            line: l + 1,
            kind,
            text,
        })
        .collect()
}

fn line_count(s: &[u8]) -> usize {
    let nl = s.iter().filter(|&&b| b == b'\n').count();
    if s.is_empty() || s.last() == Some(&b'\n') {
        nl
    } else {
        nl + 1
    }
}

fn err_line(s: &[u8], pos: usize) -> usize {
    s[..pos.min(s.len())]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

fn strip_bytes(s: &[u8], a: &Analysis) -> Vec<u8> {
    let n = s.len();
    let mut del = vec![false; n];
    for &(st, en, k) in &a.comments {
        if k == Kind::Disallowed {
            for d in &mut del[st..en] {
                *d = true;
            }
        }
    }
    let mut out_lines: Vec<Vec<u8>> = Vec::new();
    let mut flag = false;
    let mut ls = 0;
    while ls < n {
        let le = eol(s, ls);
        let mut buf: Vec<u8> = Vec::new();
        let mut touched = false;
        let mut tail_deleted = false;
        let mut pending_gap = false;
        for k in ls..le {
            if del[k] {
                touched = true;
                tail_deleted = true;
                if s[k] != b'\r' && buf.last().is_some_and(|b| !b.is_ascii_whitespace()) {
                    pending_gap = true;
                }
            } else {
                if pending_gap && !s[k].is_ascii_whitespace() {
                    buf.push(b' ');
                }
                pending_gap = false;
                tail_deleted = false;
                buf.push(s[k]);
            }
        }
        if tail_deleted {
            while buf.last().is_some_and(|b| b.is_ascii_whitespace()) {
                buf.pop();
            }
        }
        let is_blank = buf.iter().all(|b| b.is_ascii_whitespace());
        if touched && is_blank {
            flag = true;
        } else if is_blank {
            let prev_blank = out_lines
                .last()
                .is_none_or(|l| l.iter().all(|b| b.is_ascii_whitespace()));
            let prev_open = out_lines.last().is_some_and(|l| {
                let t = l.trim_ascii_end();
                t.ends_with(b"{") || t.ends_with(b"(") || t.ends_with(b"[")
            });
            if !(flag && (prev_blank || prev_open)) {
                out_lines.push(buf);
            }
        } else {
            let t = buf.trim_ascii_start();
            if flag && t.first().is_some_and(|b| matches!(b, b'}' | b')' | b']')) {
                while out_lines
                    .last()
                    .is_some_and(|l| l.iter().all(|b| b.is_ascii_whitespace()))
                {
                    out_lines.pop();
                }
            }
            flag = false;
            out_lines.push(buf);
        }
        ls = le + 1;
    }
    if flag {
        while out_lines
            .last()
            .is_some_and(|l| l.iter().all(|b| b.is_ascii_whitespace()))
        {
            out_lines.pop();
        }
    }
    let mut out = Vec::new();
    for l in out_lines {
        out.extend_from_slice(&l);
        out.push(b'\n');
    }
    if !s.is_empty() && s.last() != Some(&b'\n') && out.last() == Some(&b'\n') {
        out.pop();
    }
    out
}

fn code_signature(s: &[u8], a: &Analysis) -> Vec<u8> {
    let mut skip = vec![false; s.len()];
    for &(st, en, _) in &a.comments {
        for d in &mut skip[st..en] {
            *d = true;
        }
    }
    s.iter()
        .zip(skip)
        .filter(|(b, sk)| !sk && !b.is_ascii_whitespace())
        .map(|(b, _)| *b)
        .collect()
}

fn run_git(args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("git")
        .args(args)
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

struct Source {
    path: String,
    lang: Lang,
    data: Vec<u8>,
}

fn current_sources() -> Result<(Vec<Source>, usize), String> {
    let list = run_git(&["ls-files", "-z"])?;
    let mut v = Vec::new();
    let mut skipped = 0;
    for p in list.split(|&b| b == 0).filter(|p| !p.is_empty()) {
        let path = String::from_utf8_lossy(p).to_string();
        let Some(lang) = in_scope(&path) else {
            continue;
        };
        match fs::read(&path) {
            Ok(data) => v.push(Source { path, lang, data }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => skipped += 1,
            Err(e) => return Err(format!("{path}: {e}")),
        }
    }
    Ok((v, skipped))
}

fn base_sources(rev: &str) -> Result<Vec<Source>, String> {
    run_git(&["rev-parse", "--verify", &format!("{rev}^{{commit}}")])?;
    let list = run_git(&["ls-tree", "-r", "-z", rev])?;
    let mut want: Vec<(String, Lang, String)> = Vec::new();
    for rec in list.split(|&b| b == 0).filter(|p| !p.is_empty()) {
        let text = String::from_utf8_lossy(rec).to_string();
        let Some((meta, path)) = text.split_once('\t') else {
            continue;
        };
        let parts: Vec<&str> = meta.split(' ').collect();
        if parts.len() < 3 || parts[1] != "blob" {
            continue;
        }
        if let Some(lang) = in_scope(path) {
            want.push((path.to_string(), lang, parts[2].to_string()));
        }
    }
    let mut child = Command::new("git")
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git cat-file: {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let shas: Vec<String> = want.iter().map(|w| w.2.clone()).collect();
    let writer = std::thread::spawn(move || {
        for sha in shas {
            if writeln!(stdin, "{sha}").is_err() {
                break;
            }
        }
    });
    let mut rd = BufReader::new(child.stdout.take().unwrap());
    let mut out = Vec::new();
    for (path, lang, _) in want {
        let mut header = String::new();
        rd.read_line(&mut header).map_err(|e| e.to_string())?;
        let size: usize = header
            .split_whitespace()
            .nth(2)
            .and_then(|x| x.parse().ok())
            .ok_or_else(|| format!("{rev}:{path}: bad cat-file header {header:?}"))?;
        let mut data = vec![0u8; size];
        rd.read_exact(&mut data).map_err(|e| e.to_string())?;
        let mut nl = [0u8; 1];
        rd.read_exact(&mut nl).map_err(|e| e.to_string())?;
        out.push(Source { path, lang, data });
    }
    let _ = writer.join();
    let _ = child.wait();
    Ok(out)
}

struct Tally {
    lines: BTreeMap<Lang, usize>,
    errors: Vec<String>,
    disallowed: Vec<(String, Entry)>,
    allowed: Vec<(String, Entry)>,
    files: usize,
    largest: (usize, String),
}

fn tally(srcs: &[Source], label: &str) -> Tally {
    let mut t = Tally {
        lines: LANGS.iter().map(|&l| (l, 0)).collect(),
        errors: Vec::new(),
        disallowed: Vec::new(),
        allowed: Vec::new(),
        files: 0,
        largest: (0, String::new()),
    };
    for src in srcs {
        t.files += 1;
        let lc = line_count(&src.data);
        if lc > t.largest.0 {
            t.largest = (lc, src.path.clone());
        }
        match analyze(src.lang, &src.data) {
            Err((pos, msg)) => t.errors.push(format!(
                "{label}{}:{}: cannot tokenize: {msg}",
                src.path,
                err_line(&src.data, pos)
            )),
            Ok(a) => {
                let es = entries(&src.data, &a);
                *t.lines.get_mut(&src.lang).unwrap() += es.len();
                for e in es {
                    if e.kind == Kind::Disallowed {
                        t.disallowed.push((src.path.clone(), e));
                    } else {
                        t.allowed.push((src.path.clone(), e));
                    }
                }
            }
        }
    }
    t
}

fn pct_f(base: usize, now: usize) -> f64 {
    if base == 0 {
        0.0
    } else {
        (base as f64 - now as f64) * 100.0 / base as f64
    }
}

fn pct(base: usize, now: usize) -> String {
    format!("{:.2}", pct_f(base, now))
}

fn collect_paths(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut items: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    items.sort();
    for p in items {
        if p.is_dir() {
            collect_paths(root, &p, out);
        } else {
            out.push(p.strip_prefix(root).unwrap().to_path_buf());
        }
    }
}

fn fixture_report(dir: &Path) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    collect_paths(dir, dir, &mut paths);
    let mut counts: BTreeMap<Lang, usize> = LANGS.iter().map(|&l| (l, 0)).collect();
    let mut lines = Vec::new();
    for rel in paths {
        let rels = rel.to_string_lossy().to_string();
        let Some(lang) = lang_of(&rels) else { continue };
        let data = fs::read(dir.join(&rel)).map_err(|e| format!("{rels}: {e}"))?;
        let a =
            analyze(lang, &data).map_err(|(p, m)| format!("{rels}:{}: {m}", err_line(&data, p)))?;
        let es = entries(&data, &a);
        *counts.get_mut(&lang).unwrap() += es.len();
        for e in es {
            lines.push(format!("{rels}:{} {}", e.line, e.kind.label()));
        }
    }
    let mut out: Vec<String> = LANGS
        .iter()
        .map(|l| format!("count {} {}", l.name(), counts[l]))
        .collect();
    out.extend(lines);
    Ok(out)
}

fn self_test(dir: &Path) -> i32 {
    let mut fails = 0;
    let actual = match fixture_report(dir) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("self-test: {e}");
            return 1;
        }
    };
    let expected_text = match fs::read_to_string(dir.join("expected.txt")) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("self-test: expected.txt: {e}");
            return 1;
        }
    };
    let expected: Vec<String> = expected_text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.to_string())
        .collect();
    let max = actual.len().max(expected.len());
    for i in 0..max {
        let a = actual.get(i);
        let e = expected.get(i);
        if a != e {
            fails += 1;
            if fails <= 40 {
                eprintln!(
                    "self-test: mismatch at row {}: expected {:?}, actual {:?}",
                    i + 1,
                    e,
                    a
                );
            }
        }
    }
    let mut paths = Vec::new();
    collect_paths(dir, dir, &mut paths);
    for rel in paths {
        let rels = rel.to_string_lossy().to_string();
        let Some(lang) = lang_of(&rels) else { continue };
        let data = fs::read(dir.join(&rel)).unwrap();
        let a = analyze(lang, &data).unwrap();
        let stripped = strip_bytes(&data, &a);
        match analyze(lang, &stripped) {
            Err(_) => {
                fails += 1;
                eprintln!("self-test: {rels}: stripped output does not tokenize");
            }
            Ok(b) => {
                if b.comments.iter().any(|c| c.2 == Kind::Disallowed) {
                    fails += 1;
                    eprintln!("self-test: {rels}: disallowed comments survive --strip");
                }
                if code_signature(&data, &a) != code_signature(&stripped, &b) {
                    fails += 1;
                    eprintln!("self-test: {rels}: --strip changed code");
                }
                let before: Vec<(Kind, String)> = entries(&data, &a)
                    .into_iter()
                    .filter(|e| e.kind != Kind::Disallowed)
                    .map(|e| (e.kind, e.text))
                    .collect();
                let after: Vec<(Kind, String)> = entries(&stripped, &b)
                    .into_iter()
                    .map(|e| (e.kind, e.text))
                    .collect();
                if before != after {
                    fails += 1;
                    eprintln!("self-test: {rels}: --strip changed the allowed comments");
                }
                let again = strip_bytes(&stripped, &b);
                if again != stripped {
                    fails += 1;
                    eprintln!("self-test: {rels}: --strip is not idempotent");
                }
            }
        }
    }
    let bad: [(Lang, &[u8]); 9] = [
        (Lang::Rust, b"fn a() {}\n/* never closed\n"),
        (Lang::Js, b"let a = 1;\n/* never closed\n"),
        (Lang::Css, b"a { color: red }\n/* never closed\n"),
        (Lang::Sql, b"select 1;\n/* never closed\n"),
        (Lang::Shell, b"echo 'never closed\n"),
        (Lang::Toml, b"a = \"never closed\n"),
        (Lang::Yaml, b"a: \"never closed\n"),
        (Lang::Html, b"<p></p>\n<!-- never closed\n"),
        (Lang::Js, b"const a = `never closed\n"),
    ];
    for (lang, src) in bad {
        if analyze(lang, src).is_ok() {
            fails += 1;
            eprintln!("self-test: unterminated {} input was accepted", lang.name());
        }
    }
    if fails == 0 {
        println!("self-test: ok ({} fixture rows)", actual.len());
        0
    } else {
        eprintln!("self-test: {fails} failure(s)");
        1
    }
}

fn expand_paths(args: &[String], all: Vec<Source>) -> Vec<Source> {
    if args.is_empty() {
        return all;
    }
    all.into_iter()
        .filter(|s| {
            args.iter().any(|a| {
                let a = a.trim_start_matches("./");
                s.path == a || s.path.starts_with(&format!("{}/", a.trim_end_matches('/')))
            })
        })
        .collect()
}

fn strip_mode(args: &[String]) -> i32 {
    let all = match current_sources() {
        Ok(a) => a.0,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let selected = expand_paths(args, all);
    let mut changed = 0;
    let mut removed = 0;
    let mut failed = 0;
    for src in &selected {
        let a = match analyze(src.lang, &src.data) {
            Ok(a) => a,
            Err((p, m)) => {
                eprintln!(
                    "error: {}:{}: cannot tokenize: {m}",
                    src.path,
                    err_line(&src.data, p)
                );
                failed += 1;
                continue;
            }
        };
        let before = entries(&src.data, &a)
            .iter()
            .filter(|e| e.kind == Kind::Disallowed)
            .count();
        if before == 0 {
            continue;
        }
        let out = strip_bytes(&src.data, &a);
        let ok = match analyze(src.lang, &out) {
            Ok(b) => {
                !b.comments.iter().any(|c| c.2 == Kind::Disallowed)
                    && code_signature(&src.data, &a) == code_signature(&out, &b)
            }
            Err(_) => false,
        };
        if !ok {
            eprintln!(
                "error: {}: strip would change code or leave comments; file left untouched",
                src.path
            );
            failed += 1;
            continue;
        }
        if let Err(e) = fs::write(&src.path, &out) {
            eprintln!("error: {}: {e}", src.path);
            failed += 1;
            continue;
        }
        changed += 1;
        removed += before;
    }
    println!("strip: {changed} files changed, {removed} comment lines removed, {failed} failed");
    i32::from(failed > 0)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut base: Option<String> = None;
    let mut check = false;
    let mut min_removed: Option<f64> = None;
    let mut strip = false;
    let mut self_t = false;
    let mut print_fixtures = false;
    let mut fixtures = PathBuf::from(FIXTURE_PREFIX);
    let mut rest: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let need = |i: usize| -> String {
            args.get(i + 1).cloned().unwrap_or_else(|| {
                eprintln!("error: {} needs a value", args[i]);
                std::process::exit(2);
            })
        };
        match args[i].as_str() {
            "--base" => {
                base = Some(need(i));
                i += 1;
            }
            "--check" => check = true,
            "--min-removed" => {
                min_removed = Some(need(i).parse().unwrap_or_else(|_| {
                    eprintln!("error: --min-removed needs a number");
                    std::process::exit(2);
                }));
                i += 1;
            }
            "--strip" => strip = true,
            "--self-test" => self_t = true,
            "--print-fixtures" => print_fixtures = true,
            "--fixtures" => {
                fixtures = PathBuf::from(need(i));
                i += 1;
            }
            other if other.starts_with("--") => {
                eprintln!("error: unknown option {other}");
                std::process::exit(2);
            }
            other => rest.push(other.to_string()),
        }
        i += 1;
    }
    if self_t {
        std::process::exit(self_test(&fixtures));
    }
    if print_fixtures {
        match fixture_report(&fixtures) {
            Ok(l) => {
                for x in l {
                    println!("{x}");
                }
                return;
            }
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
    }
    if strip {
        std::process::exit(strip_mode(&rest));
    }
    if min_removed.is_some() && base.is_none() {
        eprintln!("error: --min-removed needs --base");
        std::process::exit(2);
    }
    let (now_src, skipped) = match current_sources() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };
    let now = tally(&now_src, "");
    let base_t = match &base {
        Some(rev) => match base_sources(rev) {
            Ok(s) => Some(tally(&s, &format!("{rev}:"))),
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        },
        None => None,
    };
    let mut failed = false;
    for e in now
        .errors
        .iter()
        .chain(base_t.iter().flat_map(|b| b.errors.iter()))
    {
        eprintln!("error: {e}");
        failed = true;
    }
    let now_total: usize = now.lines.values().sum();
    let base_total: Option<usize> = base_t.as_ref().map(|b| b.lines.values().sum());
    if check {
        let shown = 200;
        for (p, e) in now.disallowed.iter().take(shown) {
            println!("{p}:{}: disallowed comment: {}", e.line, e.text);
        }
        if now.disallowed.len() > shown {
            println!(
                "... and {} more disallowed comment lines",
                now.disallowed.len() - shown
            );
        }
        if !now.disallowed.is_empty() {
            println!(
                "fix: delete each comment above, or run scripts/comments.sh --strip <path>... (it keeps // SAFETY: notes and clap /// help)"
            );
            failed = true;
        }
        if let (Some(min), Some(bt)) = (min_removed, base_total) {
            let p = pct_f(bt, now_total);
            if p < min {
                eprintln!(
                    "error: {p:.2}% of comment lines removed since base, need at least {min}%"
                );
                failed = true;
            }
        }
        println!(
            "files: {} largest: {} ({} lines) skipped: {skipped}",
            now.files, now.largest.1, now.largest.0
        );
        println!(
            "comment lines: {now_total} total, {} disallowed",
            now.disallowed.len()
        );
        if !failed {
            println!("comment gate: ok");
        }
        std::process::exit(i32::from(failed));
    }
    println!(
        "{:<11} {:>8} {:>8} {:>9}",
        "language", "base", "now", "removed%"
    );
    for l in LANGS {
        match &base_t {
            Some(b) => println!(
                "{:<11} {:>8} {:>8} {:>9}",
                l.name(),
                b.lines[&l],
                now.lines[&l],
                pct(b.lines[&l], now.lines[&l])
            ),
            None => println!(
                "{:<11} {:>8} {:>8} {:>9}",
                l.name(),
                "-",
                now.lines[&l],
                "-"
            ),
        }
    }
    match base_total {
        Some(bt) => println!(
            "{:<11} {:>8} {:>8} {:>9}",
            "total",
            bt,
            now_total,
            pct(bt, now_total)
        ),
        None => println!("{:<11} {:>8} {:>8} {:>9}", "total", "-", now_total, "-"),
    }
    println!();
    println!(
        "files: {} largest: {} ({} lines) skipped: {skipped}",
        now.files, now.largest.1, now.largest.0
    );
    println!("disallowed comment lines now: {}", now.disallowed.len());
    println!();
    println!("surviving comments (file:line kind text):");
    for (p, e) in &now.allowed {
        println!("{p}:{} {} {}", e.line, e.kind.label(), e.text);
    }
    if let (Some(min), Some(bt)) = (min_removed, base_total) {
        let p = pct_f(bt, now_total);
        if p < min {
            eprintln!("error: {p:.2}% of comment lines removed since base, need at least {min}%");
            failed = true;
        }
    }
    std::process::exit(i32::from(failed));
}
