//! A small POSIX-ish shell: pipes, redirections, `&&`/`||`/`;`, quoting,
//! `$VAR`/`${VAR:-x}`/`$?`/`$(cmd)`/`$((expr))`, globbing, `if`/`for`/`while`,
//! scripts with positional arguments, history and tab completion.
//!
//! Programs run on their own fiber (`vfs::spawn`), so `exit()` or a panic in
//! a program ends just that program.

use crate::vfs::{self, Fd};
use std::io::{BufRead, Read, Write};

// ---------------------------------------------------------------- lexing

#[derive(Clone, Debug)]
enum Seg {
    Lit(String, bool), // text, quoted
    Var(String, bool), // ${...} body, quoted
    Cmd(String, bool),
    Arith(String),
}
type Word = Vec<Seg>;

#[derive(Clone, Debug)]
enum Tok {
    Word(Word),
    Op(String),
}

fn is_op_char(c: char) -> bool {
    matches!(c, '|' | '&' | ';' | '<' | '>' | '(' | ')' | '\n')
}

/// Reads up to the `)` that closes an already-open `(`, honoring quotes.
fn read_balanced(cs: &[char], i: &mut usize) -> Result<String, String> {
    let mut depth = 1;
    let mut out = String::new();
    while *i < cs.len() {
        let c = cs[*i];
        *i += 1;
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Ok(out);
                }
            }
            '\'' => {
                out.push(c);
                while *i < cs.len() && cs[*i] != '\'' {
                    out.push(cs[*i]);
                    *i += 1;
                }
                if *i < cs.len() {
                    *i += 1;
                }
                out.push('\'');
                continue;
            }
            '\\' if *i < cs.len() => {
                out.push(c);
                out.push(cs[*i]);
                *i += 1;
                continue;
            }
            _ => {}
        }
        out.push(c);
    }
    Err("unexpected end of input: missing ')'".into())
}

fn lex_dollar(cs: &[char], i: &mut usize, quoted: bool, w: &mut Word) -> Result<(), String> {
    // at cs[*i] == '$'
    *i += 1;
    let Some(&c) = cs.get(*i) else {
        w.push(Seg::Lit("$".into(), quoted));
        return Ok(());
    };
    if c == '(' {
        if cs.get(*i + 1) == Some(&'(') {
            *i += 2;
            let inner = read_balanced(cs, i)?;
            if cs.get(*i) == Some(&')') {
                *i += 1;
            }
            w.push(Seg::Arith(inner));
        } else {
            *i += 1;
            w.push(Seg::Cmd(read_balanced(cs, i)?, quoted));
        }
    } else if c == '{' {
        *i += 1;
        let mut name = String::new();
        while *i < cs.len() && cs[*i] != '}' {
            name.push(cs[*i]);
            *i += 1;
        }
        *i += 1;
        w.push(Seg::Var(name, quoted));
    } else if c.is_ascii_alphabetic() || c == '_' {
        let mut name = String::new();
        while *i < cs.len() && (cs[*i].is_ascii_alphanumeric() || cs[*i] == '_') {
            name.push(cs[*i]);
            *i += 1;
        }
        w.push(Seg::Var(name, quoted));
    } else if c.is_ascii_digit() || "?$#@*!".contains(c) {
        *i += 1;
        w.push(Seg::Var(c.to_string(), quoted));
    } else {
        w.push(Seg::Lit("$".into(), quoted));
    }
    Ok(())
}

fn lex(src: &str) -> Result<Vec<Tok>, String> {
    let cs: Vec<char> = src.chars().collect();
    let mut toks = vec![];
    let mut i = 0;
    let mut w: Word = vec![];
    let mut in_word = false;
    let flush = |w: &mut Word, in_word: &mut bool, toks: &mut Vec<Tok>| {
        if *in_word {
            toks.push(Tok::Word(std::mem::take(w)));
            *in_word = false;
        }
    };
    let lit = |w: &mut Word, c: char, q: bool| match w.last_mut() {
        Some(Seg::Lit(s, lq)) if *lq == q => s.push(c),
        _ => w.push(Seg::Lit(c.to_string(), q)),
    };
    while i < cs.len() {
        let c = cs[i];
        if c == ' ' || c == '\t' || c == '\r' {
            flush(&mut w, &mut in_word, &mut toks);
            i += 1;
        } else if c == '#' && !in_word {
            while i < cs.len() && cs[i] != '\n' {
                i += 1;
            }
        } else if c == '\\' {
            i += 1;
            if i < cs.len() {
                if cs[i] != '\n' {
                    lit(&mut w, cs[i], true);
                    in_word = true;
                }
                i += 1;
            }
        } else if c == '\'' {
            i += 1;
            in_word = true;
            let mut s = String::new();
            while i < cs.len() && cs[i] != '\'' {
                s.push(cs[i]);
                i += 1;
            }
            if i >= cs.len() {
                return Err("unterminated '".into());
            }
            i += 1;
            w.push(Seg::Lit(s, true));
        } else if c == '"' {
            i += 1;
            in_word = true;
            w.push(Seg::Lit(String::new(), true));
            loop {
                let Some(&d) = cs.get(i) else { return Err("unterminated \"".into()) };
                match d {
                    '"' => {
                        i += 1;
                        break;
                    }
                    '\\' if matches!(cs.get(i + 1), Some('$' | '`' | '"' | '\\' | '\n')) => {
                        if cs[i + 1] != '\n' {
                            lit(&mut w, cs[i + 1], true);
                        }
                        i += 2;
                    }
                    '$' => lex_dollar(&cs, &mut i, true, &mut w)?,
                    '`' => {
                        i += 1;
                        let mut s = String::new();
                        while i < cs.len() && cs[i] != '`' {
                            s.push(cs[i]);
                            i += 1;
                        }
                        i += 1;
                        w.push(Seg::Cmd(s, true));
                    }
                    _ => {
                        lit(&mut w, d, true);
                        i += 1;
                    }
                }
            }
        } else if c == '$' {
            in_word = true;
            lex_dollar(&cs, &mut i, false, &mut w)?;
        } else if c == '`' {
            in_word = true;
            i += 1;
            let mut s = String::new();
            while i < cs.len() && cs[i] != '`' {
                s.push(cs[i]);
                i += 1;
            }
            i += 1;
            w.push(Seg::Cmd(s, false));
        } else if is_op_char(c) {
            // fd-number redirections: 2> 2>> 2>&1 1>&2
            let fdnum = if in_word && (c == '>' || c == '<') {
                match w.as_slice() {
                    [Seg::Lit(s, false)] if s.len() == 1 && s.chars().all(|d| d.is_ascii_digit()) => Some(s.clone()),
                    _ => None,
                }
            } else {
                None
            };
            if fdnum.is_some() {
                w.clear();
                in_word = false;
            } else {
                flush(&mut w, &mut in_word, &mut toks);
            }
            let two: String = cs[i..(i + 2).min(cs.len())].iter().collect();
            let three: String = cs[i..(i + 3).min(cs.len())].iter().collect();
            let op = if three == ">&1" || three == ">&2" {
                three
            } else if ["||", "&&", ">>", "&>", ";;"].contains(&two.as_str()) {
                two
            } else {
                c.to_string()
            };
            i += op.chars().count();
            toks.push(Tok::Op(format!("{}{}", fdnum.unwrap_or_default(), op)));
        } else {
            lit(&mut w, c, false);
            in_word = true;
            i += 1;
        }
    }
    flush(&mut w, &mut in_word, &mut toks);
    Ok(toks)
}

// ---------------------------------------------------------------- parsing

#[derive(Clone, Debug)]
struct Redir {
    fd: usize,
    op: String, // < > >> >&1 >&2
    target: Option<Word>,
}

#[derive(Clone, Debug)]
enum Node {
    Simple { assigns: Vec<(String, Word)>, words: Vec<Word>, redirs: Vec<Redir> },
    Pipe(Vec<Node>, bool),
    And(Box<Node>, Box<Node>),
    Or(Box<Node>, Box<Node>),
    Seq(Vec<Node>),
    If(Vec<(Node, Node)>, Option<Box<Node>>),
    While(Box<Node>, Box<Node>, bool),
    For(String, Option<Vec<Word>>, Box<Node>),
    Group(Box<Node>),
    /// `cmd &`: a host command runs on the host in the background; anything else runs here, in the foreground.
    Bg(Box<Node>),
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
}

fn word_lit(w: &Word) -> Option<&str> {
    match w.as_slice() {
        [Seg::Lit(s, false)] => Some(s.as_str()),
        _ => None,
    }
}

const KEYWORDS: &[&str] = &["then", "elif", "else", "fi", "do", "done", "}"];

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }
    fn peek_kw(&self) -> Option<&str> {
        match self.peek() {
            Some(Tok::Word(w)) => word_lit(w),
            _ => None,
        }
    }
    fn peek_op(&self) -> Option<&str> {
        match self.peek() {
            Some(Tok::Op(o)) => Some(o.as_str()),
            _ => None,
        }
    }
    fn skip_newlines(&mut self) {
        while matches!(self.peek_op(), Some("\n") | Some(";")) {
            self.pos += 1;
        }
    }
    fn expect_kw(&mut self, k: &str) -> Result<(), String> {
        self.skip_newlines();
        if self.peek_kw() == Some(k) {
            self.pos += 1;
            Ok(())
        } else {
            Err(format!("syntax error: expected '{k}'"))
        }
    }

    /// list := and_or ((; | \n) and_or)*
    fn list(&mut self) -> Result<Node, String> {
        let mut items = vec![];
        loop {
            self.skip_newlines();
            match self.peek() {
                None => break,
                Some(Tok::Op(o)) if o == ")" => break,
                Some(Tok::Word(w)) if word_lit(w).map_or(false, |k| KEYWORDS.contains(&k)) => break,
                _ => {}
            }
            let item = self.and_or()?;
            match self.peek_op() {
                Some("&") => {
                    self.pos += 1;
                    items.push(Node::Bg(Box::new(item)));
                }
                Some(";") | Some("\n") => {
                    self.pos += 1;
                    items.push(item);
                }
                _ => {
                    items.push(item);
                    break;
                }
            }
        }
        Ok(if items.len() == 1 { items.pop().unwrap() } else { Node::Seq(items) })
    }

    fn and_or(&mut self) -> Result<Node, String> {
        let mut left = self.pipeline()?;
        loop {
            match self.peek_op() {
                Some("&&") => {
                    self.pos += 1;
                    self.skip_nl_only();
                    left = Node::And(Box::new(left), Box::new(self.pipeline()?));
                }
                Some("||") => {
                    self.pos += 1;
                    self.skip_nl_only();
                    left = Node::Or(Box::new(left), Box::new(self.pipeline()?));
                }
                _ => return Ok(left),
            }
        }
    }
    fn skip_nl_only(&mut self) {
        while self.peek_op() == Some("\n") {
            self.pos += 1;
        }
    }

    fn pipeline(&mut self) -> Result<Node, String> {
        let mut neg = false;
        if self.peek_kw() == Some("!") {
            neg = true;
            self.pos += 1;
        }
        let mut stages = vec![self.command()?];
        while self.peek_op() == Some("|") {
            self.pos += 1;
            self.skip_nl_only();
            stages.push(self.command()?);
        }
        Ok(if stages.len() == 1 && !neg { stages.pop().unwrap() } else { Node::Pipe(stages, neg) })
    }

    fn command(&mut self) -> Result<Node, String> {
        match self.peek_kw() {
            Some("if") => {
                self.pos += 1;
                let mut arms = vec![];
                let cond = self.list()?;
                self.expect_kw("then")?;
                let body = self.list()?;
                arms.push((cond, body));
                let mut els = None;
                loop {
                    self.skip_newlines();
                    match self.peek_kw() {
                        Some("elif") => {
                            self.pos += 1;
                            let c = self.list()?;
                            self.expect_kw("then")?;
                            let b = self.list()?;
                            arms.push((c, b));
                        }
                        Some("else") => {
                            self.pos += 1;
                            els = Some(Box::new(self.list()?));
                        }
                        Some("fi") => {
                            self.pos += 1;
                            break;
                        }
                        _ => return Err("syntax error: expected 'fi'".into()),
                    }
                }
                return Ok(Node::If(arms, els));
            }
            Some(k @ ("while" | "until")) => {
                let until = k == "until";
                self.pos += 1;
                let cond = self.list()?;
                self.expect_kw("do")?;
                let body = self.list()?;
                self.expect_kw("done")?;
                return Ok(Node::While(Box::new(cond), Box::new(body), until));
            }
            Some("for") => {
                self.pos += 1;
                let var = match self.peek() {
                    Some(Tok::Word(w)) => word_lit(w).ok_or("syntax error: bad for variable")?.to_string(),
                    _ => return Err("syntax error: bad for".into()),
                };
                self.pos += 1;
                let mut items = None;
                if self.peek_kw() == Some("in") {
                    self.pos += 1;
                    let mut v = vec![];
                    while let Some(Tok::Word(w)) = self.peek() {
                        v.push(w.clone());
                        self.pos += 1;
                    }
                    items = Some(v);
                }
                self.expect_kw("do")?;
                let body = self.list()?;
                self.expect_kw("done")?;
                return Ok(Node::For(var, items, Box::new(body)));
            }
            Some("{") => {
                self.pos += 1;
                let body = self.list()?;
                self.expect_kw("}")?;
                return Ok(Node::Group(Box::new(body)));
            }
            _ => {}
        }
        if self.peek_op() == Some("(") {
            self.pos += 1;
            let body = self.list()?;
            if self.peek_op() != Some(")") {
                return Err("syntax error: expected ')'".into());
            }
            self.pos += 1;
            return Ok(Node::Group(Box::new(body)));
        }
        let mut assigns = vec![];
        let mut words = vec![];
        let mut redirs = vec![];
        loop {
            match self.peek().cloned() {
                Some(Tok::Word(w)) => {
                    self.pos += 1;
                    if words.is_empty() {
                        if let Some(Seg::Lit(s, false)) = w.first() {
                            if let Some(eq) = s.find('=') {
                                let name = &s[..eq];
                                if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !name.starts_with(|c: char| c.is_ascii_digit()) {
                                    let mut val = w.clone();
                                    val[0] = Seg::Lit(s[eq + 1..].to_string(), false);
                                    assigns.push((name.to_string(), val));
                                    continue;
                                }
                            }
                        }
                    }
                    words.push(w);
                }
                Some(Tok::Op(o)) => {
                    let (fd, op) = match o.chars().next() {
                        Some(d) if d.is_ascii_digit() => (d.to_digit(10).unwrap() as usize, o[1..].to_string()),
                        _ => (if o.starts_with('<') { 0 } else { 1 }, o.clone()),
                    };
                    match op.as_str() {
                        ">&1" | ">&2" => {
                            self.pos += 1;
                            redirs.push(Redir { fd, op, target: None });
                        }
                        ">" | ">>" | "<" | "&>" => {
                            self.pos += 1;
                            let Some(Tok::Word(t)) = self.peek().cloned() else {
                                return Err(format!("syntax error near '{o}'"));
                            };
                            self.pos += 1;
                            if op == "&>" {
                                redirs.push(Redir { fd: 1, op: ">".into(), target: Some(t) });
                                redirs.push(Redir { fd: 2, op: ">&1".into(), target: None });
                            } else {
                                redirs.push(Redir { fd, op, target: Some(t) });
                            }
                        }
                        _ => break,
                    }
                }
                None => break,
            }
        }
        if words.is_empty() && assigns.is_empty() && redirs.is_empty() {
            return Err(match self.peek() {
                Some(Tok::Op(o)) => format!("syntax error near unexpected '{}'", if o == "\n" { "newline" } else { o }),
                Some(Tok::Word(w)) => format!("syntax error near unexpected '{}'", word_lit(w).unwrap_or("word")),
                None => "syntax error: unexpected end of input".into(),
            });
        }
        Ok(Node::Simple { assigns, words, redirs })
    }
}

fn parse(src: &str) -> Result<Node, String> {
    let toks = lex(src)?;
    let mut p = Parser { toks, pos: 0 };
    let n = p.list()?;
    if p.pos < p.toks.len() {
        return Err(match &p.toks[p.pos] {
            Tok::Op(o) => format!("syntax error near unexpected '{o}'"),
            Tok::Word(w) => format!("syntax error near unexpected '{}'", word_lit(w).unwrap_or("word")),
        });
    }
    Ok(n)
}

/// True when `src` is unfinished (open quote, `if` without `fi`...), so the
/// interactive shell should read another line.
fn incomplete(src: &str) -> bool {
    match parse(src) {
        Ok(_) => false,
        Err(e) => e.contains("unterminated") || e.contains("end of input") || e.contains("expected '"),
    }
}

// ---------------------------------------------------------------- globbing

pub fn glob_match(p: &str, s: &str) -> bool {
    fn m(p: &[char], s: &[char]) -> bool {
        match p.first() {
            None => s.is_empty(),
            Some('*') => (0..=s.len()).any(|k| m(&p[1..], &s[k..])),
            Some('?') => !s.is_empty() && m(&p[1..], &s[1..]),
            Some('[') => {
                let Some(end) = p.iter().skip(1).position(|&c| c == ']').map(|k| k + 1) else {
                    return !s.is_empty() && s[0] == '[' && m(&p[1..], &s[1..]);
                };
                if s.is_empty() {
                    return false;
                }
                let mut set = &p[1..end];
                let neg = matches!(set.first(), Some('!') | Some('^'));
                if neg {
                    set = &set[1..];
                }
                let mut hit = false;
                let mut k = 0;
                while k < set.len() {
                    if k + 2 < set.len() && set[k + 1] == '-' {
                        hit |= set[k] <= s[0] && s[0] <= set[k + 2];
                        k += 3;
                    } else {
                        hit |= set[k] == s[0];
                        k += 1;
                    }
                }
                hit != neg && m(&p[end + 1..], &s[1..])
            }
            Some(&c) => !s.is_empty() && s[0] == c && m(&p[1..], &s[1..]),
        }
    }
    let p: Vec<char> = p.chars().collect();
    let s: Vec<char> = s.chars().collect();
    m(&p, &s)
}

fn has_glob(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[')
}

fn glob(pat: &str) -> Vec<String> {
    let abs = pat.starts_with('/');
    let parts: Vec<&str> = pat.split('/').filter(|p| !p.is_empty()).collect();
    let mut cur: Vec<String> = vec![if abs { "/".into() } else { String::new() }];
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        let mut next = vec![];
        for base in &cur {
            let join = |n: &str| if base.is_empty() { n.to_string() } else if base.ends_with('/') { format!("{base}{n}") } else { format!("{base}/{n}") };
            if !has_glob(part) {
                let p = join(part);
                if std::fs::symlink_metadata(&p).is_ok() {
                    next.push(p);
                }
                continue;
            }
            let dir = if base.is_empty() { "." } else { base.as_str() };
            if let Ok(rd) = std::fs::read_dir(dir) {
                let mut names: Vec<String> = rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
                names.sort();
                for n in names {
                    if n.starts_with('.') && !part.starts_with('.') {
                        continue;
                    }
                    if glob_match(part, &n) {
                        let p = join(&n);
                        if last || std::fs::metadata(&p).map(|m| m.is_dir()).unwrap_or(false) {
                            next.push(p);
                        }
                    }
                }
            }
        }
        cur = next;
    }
    if pat.ends_with('/') {
        cur.iter().map(|c| format!("{c}/")).collect()
    } else {
        cur
    }
}

// ---------------------------------------------------------------- arithmetic

fn arith(src: &str, sh: &Shell) -> Result<i64, String> {
    struct P<'a> {
        t: Vec<String>,
        i: usize,
        sh: &'a Shell,
    }
    impl P<'_> {
        fn peek(&self) -> &str {
            self.t.get(self.i).map(|s| s.as_str()).unwrap_or("")
        }
        fn bin(&mut self, min: u8) -> Result<i64, String> {
            let mut l = self.unary()?;
            loop {
                let op = self.peek().to_string();
                let prec = match op.as_str() {
                    "||" => 1,
                    "&&" => 2,
                    "==" | "!=" => 3,
                    "<" | ">" | "<=" | ">=" => 4,
                    "+" | "-" => 5,
                    "*" | "/" | "%" => 6,
                    "**" => 7,
                    _ => return Ok(l),
                };
                if prec < min {
                    return Ok(l);
                }
                self.i += 1;
                let r = self.bin(if op == "**" { prec } else { prec + 1 })?;
                l = match op.as_str() {
                    "||" => (l != 0 || r != 0) as i64,
                    "&&" => (l != 0 && r != 0) as i64,
                    "==" => (l == r) as i64,
                    "!=" => (l != r) as i64,
                    "<" => (l < r) as i64,
                    ">" => (l > r) as i64,
                    "<=" => (l <= r) as i64,
                    ">=" => (l >= r) as i64,
                    "+" => l.wrapping_add(r),
                    "-" => l.wrapping_sub(r),
                    "*" => l.wrapping_mul(r),
                    "/" | "%" if r == 0 => return Err("division by zero".into()),
                    "/" => l / r,
                    "%" => l % r,
                    "**" => l.wrapping_pow(r.max(0) as u32),
                    _ => unreachable!(),
                };
            }
        }
        fn unary(&mut self) -> Result<i64, String> {
            let t = self.peek().to_string();
            self.i += 1;
            match t.as_str() {
                "-" => Ok(-self.unary()?),
                "+" => self.unary(),
                "!" => Ok((self.unary()? == 0) as i64),
                "(" => {
                    let v = self.bin(0)?;
                    if self.peek() != ")" {
                        return Err("missing ')'".into());
                    }
                    self.i += 1;
                    Ok(v)
                }
                "" => Err("syntax error in expression".into()),
                t if t.chars().next().unwrap().is_ascii_digit() => t.parse().map_err(|_| format!("bad number '{t}'")),
                name => Ok(self.sh.var(name).trim().parse().unwrap_or(0)),
            }
        }
    }
    let cs: Vec<char> = src.chars().collect();
    let mut t = vec![];
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        if c.is_whitespace() {
            i += 1;
        } else if c.is_ascii_alphanumeric() || c == '_' {
            let mut s = String::new();
            while i < cs.len() && (cs[i].is_ascii_alphanumeric() || cs[i] == '_') {
                s.push(cs[i]);
                i += 1;
            }
            t.push(s);
        } else {
            let two: String = cs[i..(i + 2).min(cs.len())].iter().collect();
            if ["**", "==", "!=", "<=", ">=", "&&", "||"].contains(&two.as_str()) {
                t.push(two);
                i += 2;
            } else {
                t.push(c.to_string());
                i += 1;
            }
        }
    }
    let mut p = P { t, i: 0, sh };
    let v = p.bin(0)?;
    if p.i < p.t.len() {
        return Err(format!("syntax error near '{}'", p.t[p.i]));
    }
    Ok(v)
}

// ---------------------------------------------------------------- running

#[derive(Clone)]
struct Io {
    fds: [Fd; 3],
}

thread_local! {
    static BG: std::cell::Cell<bool> = std::cell::Cell::new(false);
    static JOBS: std::cell::Cell<u32> = std::cell::Cell::new(0);
}

pub struct Shell {
    last: i32,
    args: Vec<String>, // $0, $1...
    history: Vec<String>,
    exit: Option<i32>,
}

/// The job a spawned fiber runs (see `fiber_entry`).
pub static mut JOB: Vec<String> = Vec::new();

/// Runs argv on a new fiber; returns its exit code.
fn spawn_prog(argv: Vec<String>) -> i32 {
    unsafe {
        JOB = argv;
    }
    vfs::spawn(0)
}

#[allow(static_mut_refs)]
pub fn take_job() -> Vec<String> {
    unsafe { std::mem::take(&mut JOB) }
}

const BUILTINS: &[&str] = &["cd", "pwd", "exit", "export", "unset", "set", "history", "help", "type", "which", "source", ".", "read", "shift", "time", "host"];

/// The environment as it was at startup, to tell host commands what changed.
static mut START_ENV: Option<Vec<(String, String)>> = None;

fn env_snapshot() {
    unsafe { START_ENV = Some(std::env::vars().collect()) };
}

/// `export`/`unset` for what changed since startup (COLUMNS and LINES stay
/// out: a pty carries the real size).
#[allow(static_mut_refs)]
fn env_diff() -> String {
    let start: std::collections::HashMap<String, String> = unsafe { START_ENV.clone().unwrap_or_default() }.into_iter().collect();
    let now: std::collections::HashMap<String, String> = std::env::vars().collect();
    let mut out = String::new();
    for (k, v) in &now {
        if k == "COLUMNS" || k == "LINES" || k == "PWD" || k == "OLDPWD" {
            continue;
        }
        if start.get(k) != Some(v) {
            out.push_str(&format!("export {k}={}; ", crate::host::shq(v)));
        }
    }
    for k in start.keys() {
        if !now.contains_key(k) && k != "COLUMNS" && k != "LINES" {
            out.push_str(&format!("unset {k}; "));
        }
    }
    out
}

fn tilde(s: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    if s == "~" {
        home
    } else if let Some(r) = s.strip_prefix("~/") {
        format!("{home}/{r}")
    } else {
        s.to_string()
    }
}

impl Shell {
    pub fn new(args: Vec<String>, interactive: bool) -> Shell {
        let _ = interactive;
        Shell { last: 0, args, history: vec![], exit: None }
    }

    fn var(&self, name: &str) -> String {
        match name {
            "?" => self.last.to_string(),
            "$" => "1".into(),
            "!" => "0".into(),
            "#" => self.args.len().saturating_sub(1).to_string(),
            "@" | "*" => self.args.iter().skip(1).cloned().collect::<Vec<_>>().join(" "),
            n if n.chars().all(|c| c.is_ascii_digit()) => self.args.get(n.parse::<usize>().unwrap_or(999)).cloned().unwrap_or_default(),
            n => std::env::var(n).unwrap_or_default(),
        }
    }

    fn var_expr(&mut self, body: &str) -> Result<String, String> {
        if let Some(n) = body.strip_prefix('#') {
            if !n.is_empty() {
                return Ok(self.var(n).chars().count().to_string());
            }
        }
        for op in [":-", ":=", ":+", "-", "+"] {
            if let Some(k) = body.find(op) {
                let (name, alt) = (&body[..k], &body[k + op.len()..]);
                let v = self.var(name);
                let unset = if op.starts_with(':') { v.is_empty() } else { std::env::var(name).is_err() && self.var(name).is_empty() };
                let alt = self.expand_str(alt)?;
                return Ok(match op {
                    ":-" | "-" => if unset { alt } else { v },
                    ":=" => {
                        if unset {
                            std::env::set_var(name, &alt);
                            alt
                        } else {
                            v
                        }
                    }
                    _ => if unset { String::new() } else { alt },
                });
            }
        }
        Ok(self.var(body))
    }

    /// Expands a string as if it were inside double quotes.
    fn expand_str(&mut self, s: &str) -> Result<String, String> {
        let toks = lex(&format!("\"{}\"", s.replace('"', "\\\"")))?;
        match toks.first() {
            Some(Tok::Word(w)) => Ok(self.expand(w, false)?.join(" ")),
            _ => Ok(String::new()),
        }
    }

    fn capture(&mut self, src: &str) -> Result<String, String> {
        let node = parse(src)?;
        let pipe = vfs::new_pipe();
        let io = Io { fds: [Fd::Tty, Fd::PipeW(pipe.clone()), Fd::Tty] };
        let saved = self.last;
        self.exec(&node, &io);
        let _ = saved;
        let bytes: Vec<u8> = pipe.borrow_mut().buf.drain(..).collect();
        let mut s = String::from_utf8_lossy(&bytes).into_owned();
        while s.ends_with('\n') {
            s.pop();
        }
        Ok(s)
    }

    /// Expands a word into fields (split, globbed). `split` = unquoted
    /// expansions are split on whitespace.
    fn expand(&mut self, w: &Word, split: bool) -> Result<Vec<String>, String> {
        let mut fields: Vec<(String, bool, bool)> = vec![]; // text, globbable, nonempty-or-quoted
        let mut cur = (String::new(), false, false);
        for (k, seg) in w.iter().enumerate() {
            let (val, quoted) = match seg {
                Seg::Lit(s, q) => {
                    let s = if k == 0 && !q { tilde(s) } else { s.clone() };
                    if !q && has_glob(&s) {
                        cur.1 = true;
                    }
                    cur.0.push_str(&s);
                    cur.2 |= *q || !s.is_empty();
                    continue;
                }
                Seg::Var(n, q) => (self.var_expr(n)?, *q),
                Seg::Cmd(c, q) => (self.capture(c)?, *q),
                Seg::Arith(e) => {
                    let e = self.expand_str(e)?;
                    (arith(&e, self)?.to_string(), true)
                }
            };
            if quoted || !split {
                cur.0.push_str(&val);
                cur.2 = true;
            } else {
                let mut first = true;
                let starts_ws = val.starts_with(char::is_whitespace);
                for (i, piece) in val.split_whitespace().enumerate() {
                    if (i > 0 || starts_ws) && cur.2 {
                        fields.push(std::mem::take(&mut cur));
                    }
                    if has_glob(piece) {
                        cur.1 = true;
                    }
                    cur.0.push_str(piece);
                    cur.2 = true;
                    first = false;
                }
                if !first && val.ends_with(char::is_whitespace) {
                    fields.push(std::mem::take(&mut cur));
                }
            }
        }
        if cur.2 {
            fields.push(cur);
        }
        let mut out = vec![];
        for (text, globby, _) in fields {
            if globby && split {
                let g = glob(&text);
                if g.is_empty() {
                    out.push(text);
                } else {
                    out.extend(g);
                }
            } else {
                out.push(text);
            }
        }
        Ok(out)
    }

    fn exec(&mut self, n: &Node, io: &Io) -> i32 {
        if self.exit.is_some() {
            return self.last;
        }
        let code = match n {
            Node::Seq(v) => {
                let mut c = 0;
                for x in v {
                    c = self.exec(x, io);
                    if self.exit.is_some() {
                        break;
                    }
                }
                c
            }
            Node::And(a, b) => {
                let c = self.exec(a, io);
                if c == 0 { self.exec(b, io) } else { c }
            }
            Node::Or(a, b) => {
                let c = self.exec(a, io);
                if c != 0 { self.exec(b, io) } else { c }
            }
            Node::Group(b) => self.exec(b, io),
            Node::Bg(b) => {
                BG.with(|f| f.set(true));
                let r = self.exec(b, io);
                BG.with(|f| f.set(false));
                r
            }
            Node::If(arms, els) => {
                let mut r = None;
                for (c, b) in arms {
                    if self.exec(c, io) == 0 {
                        r = Some(self.exec(b, io));
                        break;
                    }
                }
                match (r, els) {
                    (Some(c), _) => c,
                    (None, Some(e)) => self.exec(e, io),
                    (None, None) => 0,
                }
            }
            Node::While(c, b, until) => {
                let mut code = 0;
                loop {
                    let t = self.exec(c, io) == 0;
                    if t == *until || self.exit.is_some() || vfs::st().intr {
                        break;
                    }
                    code = self.exec(b, io);
                }
                code
            }
            Node::For(var, items, body) => {
                let list = match items {
                    Some(ws) => {
                        let mut v = vec![];
                        for w in ws {
                            match self.expand(w, true) {
                                Ok(f) => v.extend(f),
                                Err(e) => {
                                    eprintln!("sh: {e}");
                                    return 1;
                                }
                            }
                        }
                        v
                    }
                    None => self.args.iter().skip(1).cloned().collect(),
                };
                let mut code = 0;
                for item in list {
                    if self.exit.is_some() || vfs::st().intr {
                        break;
                    }
                    std::env::set_var(var, item);
                    code = self.exec(body, io);
                }
                code
            }
            Node::Pipe(stages, neg) => {
                let mut prev: Option<vfs::PipeRef> = None;
                let mut code = 0;
                for (i, s) in stages.iter().enumerate() {
                    let last = i + 1 == stages.len();
                    let next = if last { None } else { Some(vfs::new_pipe()) };
                    let mut sio = io.clone();
                    if let Some(p) = &prev {
                        sio.fds[0] = Fd::PipeR(p.clone());
                    }
                    if let Some(p) = &next {
                        sio.fds[1] = Fd::PipeW(p.clone());
                    }
                    code = self.exec(s, &sio);
                    prev = next;
                }
                if *neg { (code == 0) as i32 } else { code }
            }
            Node::Simple { assigns, words, redirs } => self.simple(assigns, words, redirs, io),
        };
        self.last = code;
        code
    }

    fn simple(&mut self, assigns: &[(String, Word)], words: &[Word], redirs: &[Redir], io: &Io) -> i32 {
        let mut argv = vec![];
        for w in words {
            match self.expand(w, true) {
                Ok(f) => argv.extend(f),
                Err(e) => {
                    eprintln!("sh: {e}");
                    return 1;
                }
            }
        }
        let mut vals = vec![];
        for (k, w) in assigns {
            match self.expand(w, false) {
                Ok(f) => vals.push((k.clone(), f.join(" "))),
                Err(e) => {
                    eprintln!("sh: {e}");
                    return 1;
                }
            }
        }
        // redirections
        let mut fds = io.fds.clone();
        let cwd = std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "/".into());
        for r in redirs {
            if r.fd > 2 {
                eprintln!("sh: only fds 0, 1 and 2 can be redirected");
                return 1;
            }
            let f = match r.op.as_str() {
                ">&1" => fds[1].clone(),
                ">&2" => fds[2].clone(),
                op => {
                    let t = match self.expand(r.target.as_ref().unwrap(), false) {
                        Ok(t) => t.join(" "),
                        Err(e) => {
                            eprintln!("sh: {e}");
                            return 1;
                        }
                    };
                    match vfs::st().open_path(&cwd, &t, op != "<", op == ">>") {
                        Ok(f) => f,
                        Err(e) => {
                            eprintln!("sh: {t}: {}", errstr(e));
                            return 1;
                        }
                    }
                }
            };
            fds[r.fd] = f;
        }
        if argv.is_empty() {
            for (k, v) in vals {
                std::env::set_var(k, v);
            }
            return 0;
        }
        let saved_env: Vec<(String, Option<String>)> = vals.iter().map(|(k, _)| (k.clone(), std::env::var(k).ok())).collect();
        for (k, v) in &vals {
            std::env::set_var(k, v);
        }
        let code = self.with_fds(&fds, |sh| sh.run(argv));
        for (k, v) in saved_env {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        code
    }

    /// Installs fds 0-2 for one command, runs it, and puts the old ones back.
    fn with_fds(&mut self, fds: &[Fd; 3], f: impl FnOnce(&mut Self) -> i32) -> i32 {
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        let s = vfs::st();
        let old: Vec<Option<Fd>> = (0..3).map(|i| s.fds[i].clone()).collect();
        for i in 0..3 {
            s.set_fd(i, Some(fds[i].clone()));
        }
        let code = f(self);
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        // drop stdin data std buffered from a pipe or file
        if !matches!(fds[0], Fd::Tty) {
            let mut l = std::io::stdin().lock();
            loop {
                let n = l.fill_buf().map(|b| b.len()).unwrap_or(0);
                if n == 0 {
                    break;
                }
                l.consume(n);
            }
        }
        let s = vfs::st();
        for (i, o) in old.into_iter().enumerate() {
            s.set_fd(i, o);
        }
        code
    }

    fn run(&mut self, argv: Vec<String>) -> i32 {
        let name = argv[0].clone();
        if BUILTINS.contains(&name.as_str()) {
            return self.builtin(argv);
        }
        let host = vfs::st().host;
        if host && name.contains('/') {
            // a flashbox stub, a script for flashbox's sh (no #!), or a host program
            let head = match crate::host::read(&crate::host::join(&cwd_string(), &name), Some(64)) {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("sh: {name}: {}", errstr(e));
                    return if e == vfs::ENOENT { 127 } else { 126 };
                }
            };
            if let Some(rest) = head.strip_prefix(b"#!flashbox ") {
                let mut a = argv.clone();
                a[0] = String::from_utf8_lossy(rest).trim().to_string();
                return spawn_prog(a);
            }
            if !head.starts_with(b"#!") && !head.starts_with(b"\x7fELF") && std::str::from_utf8(&head).is_ok() {
                let mut a = vec!["sh".to_string()];
                a.extend(argv);
                return spawn_prog(a);
            }
            return self.host_run(&argv);
        }
        if name.contains('/') {
            let data = match std::fs::read(&name) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("sh: {name}: {}", if e.kind() == std::io::ErrorKind::NotFound { "No such file or directory".to_string() } else { e.to_string() });
                    return if e.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 };
                }
            };
            if let Some(rest) = data.strip_prefix(b"#!flashbox ") {
                let prog = String::from_utf8_lossy(rest).trim().to_string();
                let mut a = argv.clone();
                a[0] = prog;
                return spawn_prog(a);
            }
            let mut a = vec!["sh".to_string()];
            a.extend(argv);
            return spawn_prog(a);
        }
        // Under WASI these can only describe flashbox itself; the host knows better.
        let host_first = host && matches!(name.as_str(), "uname" | "uptime");
        if crate::progs::exists(&name) && !host_first {
            return spawn_prog(argv);
        }
        if host && crate::host::has_command(&name) {
            return self.host_run(&argv);
        }
        eprintln!("sh: {name}: command not found");
        127
    }

    /// Runs a command on the host, on a pty of its own (Flash OS's ptyOpen).
    /// Whichever of stdin/stdout/stderr is the terminal is the pty, relayed
    /// both ways; a pipe or file goes through a temporary host file instead.
    fn host_run(&mut self, argv: &[String]) -> i32 {
        use crate::host::{self as h, shq};
        // A Flash movie named by its path runs through flashrun (on funkernel: a Flash OS window),
        // whether or not it's marked executable, which binfmt_misc would need.
        let swf_argv: Vec<String>;
        let argv = if argv[0].contains('/') && is_swf(&argv[0]) && std::fs::metadata("/usr/bin/flashrun").is_ok() {
            swf_argv = std::iter::once("/usr/bin/flashrun".to_string()).chain(argv.iter().cloned()).collect();
            &swf_argv[..]
        } else {
            argv
        };
        if BG.with(|f| f.get()) {
            // in the background on the host: started, not waited for (its output is dropped)
            let cmd = format!("{}cd {} && {} </dev/null >/dev/null 2>&1 & echo $!", env_diff(), shq(&cwd_string()),
                              argv.iter().map(|a| shq(a)).collect::<Vec<_>>().join(" "));
            return match h::exec(&cmd, 5000) {
                Ok((_, out, _)) => {
                    let n = JOBS.with(|j| { j.set(j.get() + 1); j.get() });
                    println!("[{n}] {}", out.trim());
                    0
                }
                Err(_) => {
                    eprintln!("sh: {}: could not start it", argv[0]);
                    126
                }
            };
        }
        let s = vfs::st();
        let fds: Vec<Fd> = (0..3).map(|i| s.fds[i].clone().unwrap_or(Fd::Tty)).collect();
        let is_tty = |f: &Fd| matches!(f, Fd::Tty);
        static mut SEQ: u32 = 0;
        let seq = unsafe {
            SEQ += 1;
            SEQ
        };
        let tag = format!("/tmp/.flashbox-{}-{}", (vfs::now_ms() as u64) % 1_000_000, seq);
        let mut cmd = env_diff();
        cmd.push_str("exec ");
        cmd.push_str(&argv.iter().map(|a| shq(a)).collect::<Vec<_>>().join(" "));
        let mut temps = vec![];
        if !is_tty(&fds[0]) {
            let mut data = vec![];
            while let Ok(chunk) = vfs::read_fd(0, 1 << 16, None) {
                if chunk.is_empty() {
                    break;
                }
                data.extend(chunk);
            }
            let f = format!("{tag}.in");
            if h::create_file(&f).and_then(|_| if data.is_empty() { Ok(()) } else { h::append(&f, &data) }).is_err() {
                eprintln!("sh: cannot write {f}");
                return 126;
            }
            cmd.push_str(&format!(" < {}", shq(&f)));
            temps.push(f);
        }
        let same_out = match (&fds[1], &fds[2]) {
            (Fd::PipeW(a), Fd::PipeW(b)) => std::rc::Rc::ptr_eq(a, b),
            (Fd::HFile(a), Fd::HFile(b)) => std::rc::Rc::ptr_eq(a, b),
            _ => false,
        };
        let out_f = format!("{tag}.out");
        let err_f = format!("{tag}.err");
        if !is_tty(&fds[1]) {
            cmd.push_str(&format!(" > {}", shq(&out_f)));
            temps.push(out_f.clone());
        }
        if !is_tty(&fds[2]) {
            if same_out {
                cmd.push_str(" 2>&1");
            } else {
                cmd.push_str(&format!(" 2> {}", shq(&err_f)));
                temps.push(err_f.clone());
            }
        }
        let (mut cols, mut rows, _) = h::term_info();
        let pty = match h::pty_open(cols, rows, &cwd_string(), &cmd) {
            Ok(p) if p > 0 => p,
            Ok(_) | Err(_) => {
                eprintln!("sh: {}: could not start it on the host", argv[0]);
                return 126;
            }
        };
        let _ = std::io::stdout().flush();
        let mut sent_intr = false;
        loop {
            let mut busy = false;
            match h::recv(pty) {
                None => break,
                Some(d) if !d.is_empty() => {
                    vfs::host_write(&d);
                    busy = true;
                }
                _ => {}
            }
            let mut keys = vec![];
            while let Some(k) = vfs::key_now() {
                keys.push(if k == b'\n' { b'\r' } else { k });
            }
            if vfs::poll_intr() {
                keys.push(3); // the pty turns it into SIGINT
                vfs::st().intr = false;
                sent_intr = true;
            }
            if !keys.is_empty() {
                h::send(pty, &keys);
                busy = true;
            }
            let (c, r, _) = h::term_info();
            if (c, r) != (cols, rows) {
                (cols, rows) = (c, r);
                h::resize(pty, cols, rows);
            }
            if !busy {
                vfs::wait(15.0);
            }
        }
        let mut code = h::exit_code(pty);
        for _ in 0..20 {
            if code.is_some() {
                break;
            }
            vfs::wait(5.0);
            code = h::exit_code(pty);
        }
        h::close(pty);
        for (fd, f) in [(1, &out_f), (2, &err_f)] {
            if temps.contains(f) {
                if let Ok(d) = h::read(f, None) {
                    let mut off = 0;
                    while off < d.len() {
                        match vfs::write_fd(fd, &d[off..(off + (1 << 16)).min(d.len())], None) {
                            Ok(n) => off += n,
                            Err(_) => break,
                        }
                    }
                }
            }
        }
        for f in temps {
            let _ = h::unlink(&f);
        }
        // fos reports a death by signal as -1
        match code {
            Some(-1) if sent_intr => 130,
            Some(-1) => 128 + 9,
            Some(c) => c,
            None => 0,
        }
    }

    fn builtin(&mut self, argv: Vec<String>) -> i32 {
        match argv[0].as_str() {
            "cd" => {
                let target = match argv.get(1).map(|s| s.as_str()) {
                    None => std::env::var("HOME").unwrap_or("/".into()),
                    Some("-") => {
                        let o = std::env::var("OLDPWD").unwrap_or(".".into());
                        println!("{o}");
                        o
                    }
                    Some(d) => d.to_string(),
                };
                // the logical path, like any POSIX shell's cd: `..` drops the last part of the path
                // as written (a link stays in it), and the runtime is given a clean absolute path
                let old = cwd_string();
                let logical = normalize(&if target.starts_with('/') { target.clone() } else { format!("{old}/{target}") });
                let physical_ok = std::fs::metadata(&logical).map(|m| m.is_dir()).unwrap_or(false);
                let chosen = if physical_ok { logical } else { target.clone() };
                match std::env::set_current_dir(&chosen) {
                    Ok(()) => {
                        std::env::set_var("OLDPWD", old);
                        let new = if physical_ok { chosen } else { normalize(&cwd_string()) };
                        if !physical_ok { let _ = std::env::set_current_dir(&new); }
                        std::env::set_var("PWD", &new);
                        0
                    }
                    Err(e) => {
                        let msg = match e.kind() {
                            std::io::ErrorKind::NotFound => "No such file or directory".to_string(),
                            _ if std::fs::metadata(&target).map(|m| !m.is_dir()).unwrap_or(false) => "Not a directory".to_string(),
                            _ => e.to_string(),
                        };
                        eprintln!("cd: {target}: {msg}");
                        1
                    }
                }
            }
            "pwd" => {
                // logical by default (the path as cd'd into); -P resolves links
                if argv.iter().skip(1).any(|a| a == "-P") {
                    match std::fs::canonicalize(cwd_string()) {
                        Ok(p) => println!("{}", p.to_string_lossy()),
                        Err(_) => println!("{}", cwd_string()),
                    }
                } else {
                    println!("{}", cwd_string());
                }
                0
            }
            "exit" => {
                let c = argv.get(1).and_then(|s| s.parse().ok()).unwrap_or(self.last);
                self.exit = Some(c);
                c
            }
            "export" => {
                if argv.len() == 1 {
                    let mut v: Vec<_> = std::env::vars().collect();
                    v.sort();
                    for (k, val) in v {
                        println!("export {k}=\"{val}\"");
                    }
                }
                for a in &argv[1..] {
                    if let Some((k, v)) = a.split_once('=') {
                        std::env::set_var(k, v);
                    } else if std::env::var(a).is_err() {
                        std::env::set_var(a, "");
                    }
                }
                0
            }
            "unset" => {
                for a in &argv[1..] {
                    std::env::remove_var(a);
                }
                0
            }
            "set" => {
                let mut v: Vec<_> = std::env::vars().collect();
                v.sort();
                for (k, val) in v {
                    println!("{k}={val}");
                }
                0
            }
            "shift" => {
                let n = argv.get(1).and_then(|s| s.parse().ok()).unwrap_or(1usize);
                if self.args.len() > n {
                    self.args.drain(1..1 + n);
                    0
                } else {
                    1
                }
            }
            "history" => {
                for (i, h) in self.history.iter().enumerate() {
                    println!("{:5}  {h}", i + 1);
                }
                0
            }
            "help" => {
                help();
                0
            }
            "type" | "which" => {
                let mut code = 0;
                for a in &argv[1..] {
                    if BUILTINS.contains(&a.as_str()) {
                        if argv[0] == "type" { println!("{a} is a shell builtin") } else { println!("{a}: shell builtin") }
                    } else if crate::progs::exists(a) {
                        if argv[0] == "type" { println!("{a} is a flashbox program") } else { println!("/bin/{a}") }
                    } else if vfs::st().host && crate::host::has_command(a) {
                        let p = crate::host::exec(&format!("command -v {}", crate::host::shq(a)), 5000).map(|r| r.1.trim().to_string()).unwrap_or_default();
                        if argv[0] == "type" { println!("{a} is {p} (host)") } else { println!("{p}") }
                    } else {
                        eprintln!("{a}: not found");
                        code = 1;
                    }
                }
                code
            }
            "source" | "." => {
                let Some(f) = argv.get(1) else {
                    eprintln!("source: filename argument required");
                    return 2;
                };
                match std::fs::read_to_string(f) {
                    Ok(src) => {
                        let saved = std::mem::replace(&mut self.args, argv[1..].to_vec());
                        let c = self.run_src(&src);
                        self.args = saved;
                        c
                    }
                    Err(e) => {
                        eprintln!("source: {f}: {e}");
                        1
                    }
                }
            }
            "read" => {
                let mut line = String::new();
                match std::io::stdin().read_line(&mut line) {
                    Ok(0) | Err(_) => 1,
                    Ok(_) => {
                        let names: Vec<&String> = argv[1..].iter().filter(|a| !a.starts_with('-')).collect();
                        let line = line.trim_end_matches('\n');
                        if names.is_empty() {
                            std::env::set_var("REPLY", line);
                        } else {
                            let mut rest = line.trim_start();
                            for (i, n) in names.iter().enumerate() {
                                if i + 1 == names.len() {
                                    std::env::set_var(n.as_str(), rest.trim_end());
                                } else {
                                    let (a, b) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
                                    std::env::set_var(n.as_str(), a);
                                    rest = b.trim_start();
                                }
                            }
                        }
                        0
                    }
                }
            }
            "host" => {
                if argv.len() < 2 {
                    eprintln!("usage: host COMMAND [ARGS...]   (runs it on the host, not in flashbox)");
                    return 2;
                }
                if !vfs::st().host {
                    eprintln!("host: there is no host here (run flashbox in Flash OS's Ruffle)");
                    return 126;
                }
                self.host_run(&argv[1..])
            }
            "time" => {
                let t0 = vfs::now_ms();
                let c = if argv.len() > 1 { self.run(argv[1..].to_vec()) } else { 0 };
                eprintln!("\nreal\t{:.3}s", (vfs::now_ms() - t0) / 1000.0);
                c
            }
            _ => 1,
        }
    }

    /// Parses and runs a script or command line.
    pub fn run_src(&mut self, src: &str) -> i32 {
        match parse(src) {
            Ok(n) => {
                let io = Io { fds: [Fd::Tty, Fd::Tty, Fd::Tty] };
                // the current fds, whatever they are
                let s = vfs::st();
                let io = Io { fds: [0, 1, 2].map(|i| s.fds.get(i).cloned().flatten().unwrap_or(io.fds[i].clone())) };
                self.exec(&n, &io)
            }
            Err(e) => {
                eprintln!("sh: {e}");
                2
            }
        }
    }

    fn prompt(&self) -> String {
        let cwd = std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or("/".into());
        let home = std::env::var("HOME").unwrap_or_default();
        let shown = if cwd == home { "~".to_string() } else if let Some(r) = cwd.strip_prefix(&format!("{home}/")) { format!("~/{r}") } else { cwd };
        let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
        let hostname = hostname();
        if vfs::st().ansi {
            // OSC 0 titles the window, as bash's prompt does on most distributions
            format!("\x1b]0;flashbox: {shown}\x07\x1b[1;32m{user}@{hostname}\x1b[0m:\x1b[1;34m{shown}\x1b[0m$ ")
        } else {
            format!("{user}@{hostname}:{shown}$ ")
        }
    }

    // ---- interactive line editing ----

    /// Reads one line. On an ANSI terminal the cursor moves within the line
    /// (Left/Right, Home/End, Ctrl-A/E/K/U/W, Delete); on the plain terminal
    /// editing happens at the end of the line.
    fn read_line(&mut self, prompt: &str) -> Option<String> {
        let ansi = vfs::st().ansi;
        vfs::term_write(prompt.as_bytes());
        let mut line: Vec<char> = vec![];
        let mut cur = 0usize;
        let mut hist = self.history.len();
        let mut last_tab = false;
        // Redraws from the cursor's old column; leaves it at `cur`.
        let redraw = |line: &[char], old: usize, cur: usize| {
            let mut out = String::new();
            if ansi {
                if old > 0 {
                    out.push_str(&format!("\x1b[{old}D"));
                }
                out.extend(line.iter());
                out.push_str("\x1b[K");
                let back = line.len() - cur;
                if back > 0 {
                    out.push_str(&format!("\x1b[{back}D"));
                }
            } else {
                out.extend(std::iter::repeat('\x08').take(old));
                out.extend(line.iter());
            }
            vfs::host_write(out.as_bytes());
        };
        loop {
            let Some(k) = vfs::get_key() else {
                vfs::term_write(b"^C\n");
                vfs::st().intr = false;
                return None;
            };
            let tab = k == 9;
            let before = (line.clone(), cur);
            match k {
                b'\r' | b'\n' => {
                    vfs::term_write(b"\n");
                    return Some(line.into_iter().collect());
                }
                8 | 127 => {
                    if cur > 0 {
                        if !ansi && cur == line.len() {
                            line.pop();
                            cur -= 1;
                            vfs::term_erase();
                            continue;
                        }
                        line.remove(cur - 1);
                        cur -= 1;
                    }
                }
                4 if line.is_empty() => {
                    vfs::term_write(b"\n(type 'exit' to leave)\n");
                    return None;
                }
                4 if cur < line.len() => {
                    line.remove(cur);
                }
                1 => cur = 0,
                5 => cur = line.len(),
                11 => line.truncate(cur),
                21 => {
                    line.drain(..cur);
                    cur = 0;
                }
                23 => {
                    let mut k = cur;
                    while k > 0 && line[k - 1] == ' ' {
                        k -= 1;
                    }
                    while k > 0 && line[k - 1] != ' ' {
                        k -= 1;
                    }
                    line.drain(k..cur);
                    cur = k;
                }
                12 => {
                    vfs::host_write(if ansi { b"\x1b[H\x1b[2J" } else { b"\x0c" });
                    vfs::term_write(prompt.as_bytes());
                    redraw(&line, 0, cur);
                    continue;
                }
                27 => {
                    // ESC [ params final | ESC O final
                    let Some(b1) = vfs::get_key() else { continue };
                    let mut params = String::new();
                    let fin = if b1 == b'[' || b1 == b'O' {
                        loop {
                            let Some(c) = vfs::get_key() else { break 0 };
                            if (0x40..=0x7e).contains(&c) {
                                break c;
                            }
                            params.push(c as char);
                        }
                    } else {
                        0
                    };
                    match (fin, params.as_str()) {
                        (b'A', _) | (b'B', _) => {
                            if fin == b'A' && hist > 0 {
                                hist -= 1;
                            } else if fin == b'B' && hist < self.history.len() {
                                hist += 1;
                            } else {
                                continue;
                            }
                            line = self.history.get(hist).map(|h| h.chars().collect()).unwrap_or_default();
                            cur = line.len();
                        }
                        (b'C', _) if ansi && cur < line.len() => cur += 1,
                        (b'D', _) if ansi && cur > 0 => cur -= 1,
                        (b'H', _) | (b'~', "1") | (b'~', "7") if ansi => cur = 0,
                        (b'F', _) | (b'~', "4") | (b'~', "8") if ansi => cur = line.len(),
                        (b'~', "3") if cur < line.len() => {
                            line.remove(cur);
                        }
                        _ => continue,
                    }
                }
                9 => {
                    let head: String = line[..cur].iter().collect();
                    let (add, list) = complete(&head);
                    if !add.is_empty() {
                        for (i, c) in add.chars().enumerate() {
                            line.insert(cur + i, c);
                        }
                        cur += add.chars().count();
                    } else if last_tab && list.len() > 1 {
                        vfs::term_write(format!("\n{}\n{prompt}", list.join("  ")).as_bytes());
                        redraw(&line, 0, cur);
                        last_tab = tab;
                        continue;
                    }
                }
                k if k >= 32 => {
                    let mut bytes = vec![k];
                    if k >= 0xC0 {
                        let more = if k >= 0xF0 { 3 } else if k >= 0xE0 { 2 } else { 1 };
                        for _ in 0..more {
                            if let Some(b) = vfs::get_key() {
                                bytes.push(b);
                            }
                        }
                    }
                    for c in String::from_utf8_lossy(&bytes).chars() {
                        line.insert(cur, c);
                        cur += 1;
                    }
                    if cur == line.len() {
                        // typing at the end: just echo it
                        let echo: String = line[before.1..].iter().collect();
                        vfs::host_write(echo.as_bytes());
                        last_tab = tab;
                        continue;
                    }
                }
                _ => {}
            }
            if (line.clone(), cur) != before {
                if !ansi {
                    // the plain terminal can only redraw from the end
                    redraw(&line, before.0.len(), line.len());
                    cur = line.len();
                } else {
                    redraw(&line, before.1, cur);
                }
            }
            last_tab = tab;
        }
    }

    pub fn interactive_loop(&mut self) {
        env_snapshot();
        loop {
            vfs::st().intr = false;
            let p = self.prompt();
            let Some(mut src) = self.read_line(&p) else { continue };
            while incomplete(&src) {
                match self.read_line("> ") {
                    Some(more) => {
                        src.push('\n');
                        src.push_str(&more);
                    }
                    None => {
                        src.clear();
                        break;
                    }
                }
            }
            if src.trim().is_empty() {
                continue;
            }
            if self.history.last() != Some(&src) {
                self.history.push(src.clone());
            }
            let (cols, rows, _) = crate::host::term_info();
            std::env::set_var("COLUMNS", cols.to_string());
            std::env::set_var("LINES", rows.to_string());
            self.run_src(&src);
            if vfs::st().intr {
                vfs::term_write(b"\n");
            }
            if let Some(c) = self.exit.take() {
                // Run by Flash OS's terminal, the window is the session: exit ends it (and closes the window)
                if vfs::st().host {
                    std::process::exit(c);
                }
                vfs::term_write(format!("[exit {c}: this is the only shell, so here is a fresh prompt]\n").as_bytes());
                self.last = c;
            }
        }
    }
}

/// Completes the last word of `line`: (text to append, candidates).
fn complete(line: &str) -> (String, Vec<String>) {
    let start = line.rfind(|c: char| c.is_whitespace() || "|;&<>".contains(c)).map(|k| k + 1).unwrap_or(0);
    let word = &line[start..];
    let first = line[..start].trim_end().is_empty() || line[..start].trim_end().ends_with(|c: char| "|;&".contains(c));
    let mut cands: Vec<String> = vec![];
    if first && !word.contains('/') {
        cands.extend(BUILTINS.iter().map(|s| s.to_string()));
        cands.extend(crate::progs::names().map(String::from));
        cands.extend(["if", "then", "else", "fi", "for", "while", "do", "done"].map(String::from));
        if vfs::st().host && !word.is_empty() {
            cands.extend(crate::host::path_commands().iter().filter(|c| c.starts_with(word)).cloned());
        }
        cands.retain(|c| c.starts_with(word));
        cands.sort();
        cands.dedup();
    } else {
        let w = tilde(word);
        let (dir, base) = match w.rfind('/') {
            Some(k) => (w[..k + 1].to_string(), w[k + 1..].to_string()),
            None => (String::new(), w.clone()),
        };
        if let Ok(rd) = std::fs::read_dir(if dir.is_empty() { "." } else { &dir }) {
            for e in rd.filter_map(|e| e.ok()) {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.starts_with(&base) && (!n.starts_with('.') || base.starts_with('.')) {
                    let slash = if e.file_type().map(|t| t.is_dir()).unwrap_or(false) { "/" } else { "" };
                    cands.push(format!("{n}{slash}"));
                }
            }
        }
        cands.sort();
        let prefix_len = base.len();
        let lcp = common_prefix(&cands);
        let mut add = lcp.get(prefix_len..).unwrap_or("").to_string();
        if cands.len() == 1 && !add.ends_with('/') {
            add.push(' ');
        }
        return (add, cands);
    }
    let lcp = common_prefix(&cands);
    let mut add = lcp.get(word.len()..).unwrap_or("").to_string();
    if cands.len() == 1 {
        add.push(' ');
    }
    (add, cands)
}

fn common_prefix(v: &[String]) -> String {
    let Some(first) = v.first() else { return String::new() };
    let mut n = first.len();
    for s in v {
        n = n.min(first.bytes().zip(s.bytes()).take_while(|(a, b)| a == b).count());
    }
    while !first.is_char_boundary(n) {
        n -= 1;
    }
    first[..n].to_string()
}

/// Does the file start with a SWF header (FWS, CWS or ZWS)?
fn is_swf(path: &str) -> bool {
    use std::io::Read;
    let mut b = [0u8; 3];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut b)).is_ok() && matches!(&b, b"FWS" | b"CWS" | b"ZWS")
}

/// `.` and `..` worked out in the text of an absolute path (no links followed).
fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for c in path.split('/') {
        match c {
            "" | "." => {}
            ".." => { parts.pop(); }
            _ => parts.push(c),
        }
    }
    format!("/{}", parts.join("/"))
}

fn cwd_string() -> String {
    std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "/".into())
}

fn hostname() -> String {
    static mut NAME: Option<String> = None;
    #[allow(static_mut_refs)]
    unsafe {
        NAME.get_or_insert_with(|| {
            std::fs::read_to_string("/etc/hostname").map(|s| s.trim().to_string()).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "flash".into())
        })
        .clone()
    }
}

pub fn errstr(e: i32) -> &'static str {
    match e {
        vfs::ENOENT => "No such file or directory",
        vfs::EISDIR => "Is a directory",
        vfs::ENOTDIR => "Not a directory",
        vfs::EEXIST => "File exists",
        vfs::EPERM => "Operation not permitted",
        _ => "I/O error",
    }
}

fn help() {
    let mut names: Vec<&str> = crate::progs::names().collect();
    names.sort();
    println!("flashbox shell. Programs in /bin:\n");
    let w = (crate::host::term_info().0 / 12).max(1);
    for row in names.chunks(w) {
        println!("  {}", row.iter().map(|n| format!("{n:<11}")).collect::<String>());
    }
    println!(
        "\nBuiltins: {}\n\nSyntax: pipes |, redirections > >> < 2> 2>&1 &>, && || ;, quotes, $VAR ${{VAR:-x}},
$(cmd), $((math)), globs * ? [a-z], if/elif/else/fi, for/while/until ... do/done, {{ ...; }}.
Keys: Tab completes, Up/Down history, Ctrl-C interrupts, Ctrl-L clears, Ctrl-U erases.
Most programs take --help.",
        BUILTINS.join(" ")
    );
    if vfs::st().host {
        println!(
            "\nOn the host: any other command (vim, git, python3...) runs on the host Linux on a pty
of its own; `host CMD` runs one there even if flashbox has a program of that name.
Files are the host's."
        );
    }
}

/// `sh [-c CMD | FILE [ARGS...]]`
pub fn sh_main(argv: &[String]) -> i32 {
    if argv.len() >= 3 && argv[1] == "-c" {
        let mut sh = Shell::new(argv[2..].to_vec(), false);
        let c = sh.run_src(&argv[2]);
        return sh.exit.unwrap_or(c);
    }
    if argv.len() >= 2 {
        let src = match std::fs::read_to_string(&argv[1]) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("sh: {}: {e}", argv[1]);
                return 127;
            }
        };
        let mut sh = Shell::new(argv[1..].to_vec(), false);
        let c = sh.run_src(&src);
        return sh.exit.unwrap_or(c);
    }
    let mut src = String::new();
    let _ = std::io::stdin().read_to_string(&mut src);
    let mut sh = Shell::new(vec!["sh".into()], false);
    let c = sh.run_src(&src);
    sh.exit.unwrap_or(c)
}
