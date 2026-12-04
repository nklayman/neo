use neo_diag::{Diagnostic, FileId, Span};

use crate::token::{Keyword, Operator, Symbol, Token, TokenKind};

/// Output of lexing a source file: all tokens (terminated by [`TokenKind::Eof`])
/// and any lexical diagnostics encountered.
#[derive(Debug, Clone)]
pub struct LexResult {
    pub tokens: Vec<Token>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Tokenize an entire Neo source file into UTF-8 byte-span accurate tokens.
pub fn lex(file: FileId, source: &str) -> LexResult {
    let mut lexer = Lexer::new(file, source);
    let mut tokens = Vec::new();
    loop {
        let tok = lexer.next_token();
        let is_eof = matches!(tok.kind, TokenKind::Eof);
        tokens.push(tok);
        if is_eof {
            break;
        }
    }
    LexResult {
        tokens,
        diagnostics: lexer.diagnostics,
    }
}

/// Stateful UTF-8 byte-indexed lexer for Neo source text.
pub struct Lexer<'a> {
    file: FileId,
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    pub diagnostics: Vec<Diagnostic>,
}

impl<'a> Lexer<'a> {
    pub fn new(file: FileId, src: &'a str) -> Self {
        let pos = if src.starts_with('\u{FEFF}') {
            '\u{FEFF}'.len_utf8()
        } else {
            0
        };
        Self {
            file,
            src,
            bytes: src.as_bytes(),
            pos,
            diagnostics: Vec::new(),
        }
    }

    fn peek_byte(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn eat_byte(&mut self, expected: u8) -> bool {
        if self.peek_byte() == Some(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn span(&self, start: usize, end: usize) -> Span {
        Span::new(self.file, start, end)
    }

    fn skip_whitespace(&mut self) {
        while let Some(b) = self.peek_byte() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'\x0C') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn skip_line_comment(&mut self) {
        while let Some(b) = self.peek_byte() {
            if b == b'\n' || b == b'\r' {
                break;
            }
            self.pos += 1;
        }
    }

    pub fn next_token(&mut self) -> Token {
        loop {
            self.skip_whitespace();
            let start = self.pos;

            let Some(b) = self.peek_byte() else {
                return Token::new(TokenKind::Eof, Span::point(self.file, self.src.len()));
            };

            // Line comment `// ...`
            if b == b'/' && self.bytes.get(self.pos + 1) == Some(&b'/') {
                self.pos += 2;
                self.skip_line_comment();
                continue;
            }

            // Identifier or keyword
            if is_ident_start(b) {
                self.pos += 1;
                while let Some(nb) = self.peek_byte() {
                    if is_ident_continue(nb) {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                let text = &self.src[start..self.pos];
                let span = self.span(start, self.pos);
                let kind = match Keyword::from_ident(text) {
                    Some(kw) => TokenKind::Keyword(kw),
                    None => TokenKind::Ident(text.to_string()),
                };
                return Token::new(kind, span);
            }

            // Integer literal (decimal or `0x`/`0X` hex)
            if b.is_ascii_digit() {
                return self.lex_number(start, b);
            }

            // Single-line string literal `"..."`
            if b == b'"' {
                return self.lex_string(start);
            }

            // Single- and multi-character operators & symbols
            if let Some(kind) = self.lex_punct(b) {
                return Token::new(kind, self.span(start, self.pos));
            }

            // Unrecognized character: consume one full UTF-8 scalar value.
            let ch = self.src[start..].chars().next().unwrap();
            self.pos += ch.len_utf8();
            let span = self.span(start, self.pos);
            let raw = self.src[start..self.pos].to_string();
            self.diagnostics.push(Diagnostic::error(
                "unexpected_character",
                span,
                format!("Unexpected character `{raw}`."),
            ));
            return Token::new(TokenKind::Invalid(raw), span);
        }
    }

    fn lex_number(&mut self, start: usize, first: u8) -> Token {
        self.pos += 1;
        let parsed = if first == b'0' && matches!(self.peek_byte(), Some(b'x' | b'X')) {
            self.pos += 1;
            let digits_start = self.pos;
            while let Some(b) = self.peek_byte() {
                if b.is_ascii_hexdigit() {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            let digits = &self.src[digits_start..self.pos];
            if digits.is_empty() {
                None
            } else {
                u128::from_str_radix(digits, 16).ok()
            }
        } else {
            while let Some(b) = self.peek_byte() {
                if b.is_ascii_digit() {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            self.src[start..self.pos].parse::<u128>().ok()
        };

        let span = self.span(start, self.pos);
        match parsed {
            Some(val) => Token::new(TokenKind::Number(val), span),
            None => {
                let raw = self.src[start..self.pos].to_string();
                self.diagnostics.push(Diagnostic::error(
                    "invalid_number_literal",
                    span,
                    format!("`{raw}` is not a valid integer literal."),
                ));
                Token::new(TokenKind::Invalid(raw), span)
            }
        }
    }

    fn lex_string(&mut self, start: usize) -> Token {
        // Consume opening `"`
        self.pos += 1;
        let content_start = self.pos;
        while let Some(b) = self.peek_byte() {
            if b == b'"' || b == b'\n' || b == b'\r' {
                break;
            }
            if b == b'\\' {
                self.pos += 1;
                match self.peek_byte() {
                    None | Some(b'\n' | b'\r') => break,
                    Some(_) => {
                        let ch = self.src[self.pos..].chars().next().unwrap();
                        self.pos += ch.len_utf8();
                    }
                }
            } else {
                let ch = self.src[self.pos..].chars().next().unwrap();
                self.pos += ch.len_utf8();
            }
        }
        let content_end = self.pos;
        let closed = self.eat_byte(b'"');
        let span = self.span(start, self.pos);
        if !closed {
            self.diagnostics.push(Diagnostic::error(
                "unterminated_string",
                span,
                "String literal was not terminated before end of line or file.",
            ));
        }
        let content = self.src[content_start..content_end].to_string();
        Token::new(TokenKind::String(content), span)
    }

    fn lex_punct(&mut self, b: u8) -> Option<TokenKind> {
        self.pos += 1;
        let kind = match b {
            b'(' => TokenKind::Symbol(Symbol::LParen),
            b')' => TokenKind::Symbol(Symbol::RParen),
            b'[' => TokenKind::Symbol(Symbol::LBracket),
            b']' => TokenKind::Symbol(Symbol::RBracket),
            b'{' => TokenKind::Symbol(Symbol::LBrace),
            b'}' => TokenKind::Symbol(Symbol::RBrace),
            b',' => TokenKind::Symbol(Symbol::Comma),
            b'.' => {
                if self.eat_byte(b'.') {
                    if self.eat_byte(b'=') {
                        TokenKind::Operator(Operator::RangeInclusive)
                    } else {
                        TokenKind::Operator(Operator::Range)
                    }
                } else {
                    TokenKind::Symbol(Symbol::Dot)
                }
            }
            b';' => TokenKind::Symbol(Symbol::Semicolon),
            b'?' => TokenKind::Symbol(Symbol::Question),
            b'@' => TokenKind::Symbol(Symbol::At),
            b':' => {
                if self.eat_byte(b':') {
                    TokenKind::Symbol(Symbol::DoubleColon)
                } else {
                    TokenKind::Symbol(Symbol::Colon)
                }
            }
            b'#' => {
                if self.eat_byte(b'#') {
                    TokenKind::Operator(Operator::Cat)
                } else {
                    TokenKind::Symbol(Symbol::Hash)
                }
            }
            b'=' => {
                if self.eat_byte(b'=') {
                    TokenKind::Operator(Operator::Eq)
                } else if self.eat_byte(b'>') {
                    TokenKind::Symbol(Symbol::FatArrow)
                } else {
                    TokenKind::Operator(Operator::Assign)
                }
            }
            b'+' => TokenKind::Operator(Operator::Plus),
            b'-' => {
                if self.eat_byte(b'>') {
                    TokenKind::Symbol(Symbol::Arrow)
                } else {
                    TokenKind::Operator(Operator::Minus)
                }
            }
            b'*' => TokenKind::Operator(Operator::Mul),
            b'/' => TokenKind::Operator(Operator::Div),
            b'%' => TokenKind::Operator(Operator::Mod),
            b'^' => TokenKind::Operator(Operator::BitXor),
            b'~' => TokenKind::Operator(Operator::BitNot),
            b'!' => {
                if self.eat_byte(b'=') {
                    TokenKind::Operator(Operator::Ne)
                } else {
                    TokenKind::Operator(Operator::Not)
                }
            }
            b'<' => {
                if self.eat_byte(b'=') {
                    TokenKind::Operator(Operator::Le)
                } else if self.eat_byte(b'<') {
                    TokenKind::Operator(Operator::Shl)
                } else {
                    TokenKind::Operator(Operator::Lt)
                }
            }
            b'>' => {
                if self.eat_byte(b'=') {
                    TokenKind::Operator(Operator::Ge)
                } else if self.eat_byte(b'>') {
                    if self.eat_byte(b'>') {
                        TokenKind::Operator(Operator::Sar)
                    } else {
                        TokenKind::Operator(Operator::Shr)
                    }
                } else {
                    TokenKind::Operator(Operator::Gt)
                }
            }
            b'&' => {
                if self.eat_byte(b'&') {
                    TokenKind::Operator(Operator::And)
                } else {
                    TokenKind::Operator(Operator::BitAnd)
                }
            }
            b'|' => {
                if self.eat_byte(b'|') {
                    TokenKind::Operator(Operator::Or)
                } else {
                    TokenKind::Operator(Operator::BitOr)
                }
            }
            _ => {
                self.pos -= 1;
                return None;
            }
        };
        Some(kind)
    }
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}
