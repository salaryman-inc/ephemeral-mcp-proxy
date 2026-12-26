use anyhow::Result;
use std::path::{Path, PathBuf};

struct Cursor<'a> {
    bytes: &'a [u8],
    i: usize,
    line: usize,
    col: usize,
}

impl<'a> Cursor<'a> {
    const fn new(source: &'a str) -> Self {
        Self {
            bytes: source.as_bytes(),
            i: 0,
            line: 1,
            col: 1,
        }
    }

    const fn is_eof(&self) -> bool {
        self.i >= self.bytes.len()
    }

    fn advance(&mut self) {
        if self.bytes[self.i] == b'\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        self.i += 1;
    }

    fn skip_raw_string(&mut self, content_start: usize, hashes: usize) {
        self.col += content_start - self.i;
        self.i = content_start;
        while !self.is_eof() {
            if self.bytes[self.i] == b'"' {
                let mut matched = 0usize;
                while matched < hashes && self.bytes.get(self.i + 1 + matched) == Some(&b'#') {
                    matched += 1;
                }
                if matched == hashes {
                    self.col += 1 + hashes;
                    self.i += 1 + hashes;
                    return;
                }
            }
            self.advance();
        }
    }

    fn skip_quoted_string(&mut self) {
        self.advance();
        while !self.is_eof() {
            match self.bytes[self.i] {
                b'\\' => {
                    self.advance();
                    if !self.is_eof() {
                        self.advance();
                    }
                }
                b'"' => {
                    self.advance();
                    return;
                }
                _ => self.advance(),
            }
        }
    }

    fn try_skip_char_literal(&mut self) -> bool {
        let Some(next) = self.bytes.get(self.i + 1).copied() else {
            return false;
        };
        if next == b'\\' {
            self.advance();
            self.advance();
            while !self.is_eof() && self.bytes[self.i] != b'\'' && self.bytes[self.i] != b'\n' {
                self.advance();
            }
            if !self.is_eof() && self.bytes[self.i] == b'\'' {
                self.advance();
            }
            return true;
        }
        if self.bytes.get(self.i + 2) == Some(&b'\'') {
            self.advance();
            self.advance();
            self.advance();
            return true;
        }
        false
    }

    fn skip_block_comment(&mut self) {
        self.advance();
        self.advance();
        let mut depth = 1usize;
        while !self.is_eof() && depth > 0 {
            if self.bytes[self.i] == b'/' && self.bytes.get(self.i + 1) == Some(&b'*') {
                depth += 1;
                self.advance();
            } else if self.bytes[self.i] == b'*' && self.bytes.get(self.i + 1) == Some(&b'/') {
                depth -= 1;
                self.advance();
            }
            self.advance();
        }
    }
}

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            collect_rust_files(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
    Ok(())
}

fn try_raw_string_start(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    let prev_is_ident = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
    if prev_is_ident {
        return None;
    }
    let mut pos = i;
    if matches!(bytes.get(pos), Some(b'b' | b'c')) {
        pos += 1;
    }
    if bytes.get(pos) != Some(&b'r') {
        return None;
    }
    pos += 1;
    let mut hashes = 0usize;
    while bytes.get(pos) == Some(&b'#') {
        hashes += 1;
        pos += 1;
    }
    if bytes.get(pos) == Some(&b'"') {
        Some((pos + 1, hashes))
    } else {
        None
    }
}

fn find_comments(source: &str) -> Vec<(usize, usize, &'static str)> {
    let mut cursor = Cursor::new(source);
    let mut findings = Vec::new();

    while !cursor.is_eof() {
        if let Some((content_start, hashes)) = try_raw_string_start(cursor.bytes, cursor.i) {
            cursor.skip_raw_string(content_start, hashes);
            continue;
        }

        let b = cursor.bytes[cursor.i];
        if b == b'"' {
            cursor.skip_quoted_string();
            continue;
        }
        if b == b'\'' && cursor.try_skip_char_literal() {
            continue;
        }
        if b == b'/' && cursor.bytes.get(cursor.i + 1) == Some(&b'/') {
            findings.push((cursor.line, cursor.col, "line comment"));
            while !cursor.is_eof() && cursor.bytes[cursor.i] != b'\n' {
                cursor.advance();
            }
            continue;
        }
        if b == b'/' && cursor.bytes.get(cursor.i + 1) == Some(&b'*') {
            findings.push((cursor.line, cursor.col, "block comment"));
            cursor.skip_block_comment();
            continue;
        }
        cursor.advance();
    }

    findings
}

#[test]
fn repository_contains_no_rust_comments() -> Result<()> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_rust_files(&manifest_dir.join("src"), &mut files)?;
    collect_rust_files(&manifest_dir.join("tests"), &mut files)?;
    files.sort();

    let mut violations = Vec::new();
    for file in files {
        let source = std::fs::read_to_string(&file)?;
        for (line, col, kind) in find_comments(&source) {
            let rel = file.strip_prefix(&manifest_dir).unwrap_or(&file);
            violations.push(format!(
                "{}:{}:{}: forbidden {kind}",
                rel.display(),
                line,
                col
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "Code comments are disallowed by repository lint rules:\n{}",
        violations.join("\n")
    );
    Ok(())
}

#[test]
fn comment_scanner_ignores_strings_and_catches_real_comments() {
    let clean = concat!(
        "let url = \"http://127.0.0.1:8000/mcp\";\n",
        "let raw = r#\"/* not a comment */ // also not\"#;\n",
        "let slash = '/';\n"
    );
    assert_eq!(find_comments(clean), Vec::new());

    let line_comment = format!("let x = 1; {} nope\n", "//");
    assert_eq!(find_comments(&line_comment).len(), 1);

    let block_comment = format!("let x = {} nope {} 1;\n", "/*", "*/");
    assert_eq!(find_comments(&block_comment).len(), 1);
}
