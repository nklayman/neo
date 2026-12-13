use std::collections::HashMap;

use neo_diag::{Diagnostic, FileId, Span};

use crate::ast::*;
use crate::completion::{CompletionContext, CompletionProbe};
use crate::lexer::lex;
use crate::precedence::{Precedence, compare_precedence};
use crate::token::{Keyword, Operator, Symbol, Token, TokenKind};

/// Parse a single Neo source file into an AST and a list of diagnostics.
pub fn parse_file(file: FileId, source: &str) -> ParseResult {
    let lex_result = lex(file, source);
    let mut parser = Parser::new(file, lex_result.tokens, lex_result.diagnostics);
    let ast = parser.parse_source_file();
    ParseResult {
        ast,
        diagnostics: parser.diagnostics,
    }
}

const MAX_PARSE_DEPTH: usize = 256;

pub(crate) struct Parser {
    file: FileId,
    tokens: Vec<Token>,
    pos: usize,
    depth: usize,
    diagnostics: Vec<Diagnostic>,
    completion: Option<CompletionProbe>,
}

impl Parser {
    fn new(file: FileId, tokens: Vec<Token>, diagnostics: Vec<Diagnostic>) -> Self {
        Self {
            file,
            tokens,
            pos: 0,
            depth: 0,
            diagnostics,
            completion: None,
        }
    }

    pub(crate) fn new_with_probe(
        file: FileId,
        tokens: Vec<Token>,
        diagnostics: Vec<Diagnostic>,
        probe: CompletionProbe,
    ) -> Self {
        Self {
            file,
            tokens,
            pos: 0,
            depth: 0,
            diagnostics,
            completion: Some(probe),
        }
    }

    pub(crate) fn take_completion_result(&mut self) -> Option<CompletionContext> {
        self.completion.as_mut().and_then(|p| p.result.take())
    }

    fn is_cursor_ident(&self, ident: &Ident) -> bool {
        self.completion
            .as_ref()
            .is_some_and(|p| p.is_cursor_span(ident.span))
    }

    fn current_cursor_ident_prefix(&self) -> Option<&str> {
        let probe = self.completion.as_ref()?;
        let tok = self.current();
        if probe.is_cursor_span(tok.span)
            && let TokenKind::Ident(ref name) = tok.kind
        {
            return name.get(..probe.prefix_len());
        }
        None
    }

    fn record_completion(&mut self, ctx: CompletionContext) {
        if let Some(ref mut probe) = self.completion {
            probe.record(ctx);
        }
    }

    fn check_type_expr_completion(&mut self, ty: &Expr) {
        if let Expr::Ident(id) = ty
            && self.is_cursor_ident(id)
        {
            self.record_completion(CompletionContext::TypeAnnotation);
        }
    }

    fn finish_import_completion(&mut self, import_span: Span) {
        if let Some(ref mut probe) = self.completion
            && probe.result.is_none()
            && probe.span_contains_cursor(import_span)
        {
            probe.record(CompletionContext::ImportSuppress);
        }
    }

    fn completion_found(&self) -> bool {
        self.completion
            .as_ref()
            .is_some_and(|p| p.result.is_some())
    }

    fn current(&self) -> &Token {
        self.tokens
            .get(self.pos)
            .unwrap_or_else(|| self.tokens.last().expect("token stream always ends with Eof"))
    }

    fn peek_kind(&self, offset: usize) -> &TokenKind {
        self.tokens
            .get(self.pos + offset)
            .map(|t| &t.kind)
            .unwrap_or(&TokenKind::Eof)
    }

    fn prev_span(&self) -> Span {
        if self.pos > 0 {
            self.tokens[self.pos - 1].span
        } else {
            Span::point(self.file, 0)
        }
    }

    fn span_from(&self, start: Span) -> Span {
        start.merge(self.prev_span())
    }

    fn is_eof(&self) -> bool {
        matches!(self.current().kind, TokenKind::Eof)
    }

    fn advance(&mut self) -> Token {
        let tok = self.current().clone();
        if !matches!(tok.kind, TokenKind::Eof) {
            self.pos += 1;
        }
        tok
    }

    fn is_symbol(&self, sym: Symbol) -> bool {
        matches!(self.current().kind, TokenKind::Symbol(s) if s == sym)
    }

    fn peek_keyword(&self) -> Option<Keyword> {
        match self.current().kind {
            TokenKind::Keyword(kw) => Some(kw),
            _ => None,
        }
    }

    fn current_operator(&self) -> Option<Operator> {
        match self.current().kind {
            TokenKind::Operator(op) => Some(op),
            _ => None,
        }
    }

    fn take_if_symbol(&mut self, sym: Symbol) -> bool {
        if self.is_symbol(sym) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn require_symbol(&mut self, sym: Symbol) -> bool {
        self.require_symbol_opt_consume(sym, true)
    }

    fn require_symbol_opt_consume(&mut self, sym: Symbol, consume: bool) -> bool {
        if self.is_symbol(sym) {
            if consume {
                self.advance();
            }
            true
        } else {
            self.unexpected(&format!("`{sym}`"));
            false
        }
    }

    fn take_if_operator(&mut self, op: Operator) -> bool {
        if self.current_operator() == Some(op) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn require_operator(&mut self, op: Operator) -> bool {
        if self.take_if_operator(op) {
            true
        } else {
            self.unexpected(&format!("`{op}`"));
            false
        }
    }

    fn take_if_keyword(&mut self, kw: Keyword) -> bool {
        if self.peek_keyword() == Some(kw) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn take_if_ident(&mut self) -> Option<Ident> {
        if matches!(self.current().kind, TokenKind::Ident(_)) {
            let tok = self.advance();
            if let TokenKind::Ident(name) = tok.kind {
                return Some(Ident::new(name, tok.span));
            }
        }
        None
    }

    fn take_ident(&mut self) -> Option<Ident> {
        let ident = self.take_if_ident();
        if ident.is_none() {
            self.unexpected("identifier");
        }
        ident
    }

    fn take_if_number(&mut self) -> Option<(u128, Span)> {
        if let TokenKind::Number(v) = self.current().kind {
            let span = self.advance().span;
            return Some((v, span));
        }
        None
    }

    fn take_number(&mut self) -> Option<(u128, Span)> {
        let num = self.take_if_number();
        if num.is_none() {
            self.unexpected("number");
        }
        num
    }

    fn unexpected(&mut self, expected: &str) {
        let tok = self.current().clone();
        self.unexpected_token(&tok, expected);
    }

    fn unexpected_token(&mut self, tok: &Token, expected: &str) {
        if matches!(tok.kind, TokenKind::Invalid(_)) {
            return;
        }
        self.diagnostics.push(Diagnostic::error(
            "unexpected_token",
            tok.span,
            format!("Unexpected token {}, expected {expected}.", tok.kind),
        ));
    }

    /// Look ahead from just after `(` to determine if this starts a lambda
    /// parameter list `([ident (, ident)* [,]?]) =>`.
    /// Bails out immediately on any token not valid in a lambda parameter list
    /// so unclosed `(` never causes quadratic scanning.
    fn is_lambda_start(&self) -> bool {
        let mut idx = self.pos;
        while let Some(tok) = self.tokens.get(idx) {
            match tok.kind {
                TokenKind::Ident(_) | TokenKind::Symbol(Symbol::Comma) => {
                    idx += 1;
                }
                TokenKind::Symbol(Symbol::RParen) => {
                    return matches!(
                        self.tokens.get(idx + 1).map(|t| &t.kind),
                        Some(TokenKind::Symbol(Symbol::FatArrow))
                    );
                }
                _ => return false,
            }
        }
        false
    }

    /// Emit `max_nesting_depth_exceeded` and iteratively skip over the deeply nested
    /// construct so unwinding finishes cleanly without cascading errors or stack overflow.
    fn handle_depth_exceeded(&mut self) -> Expr {
        let span = self.current().span;
        self.diagnostics.push(Diagnostic::error(
            "max_nesting_depth_exceeded",
            span,
            format!("Maximum nesting depth ({MAX_PARSE_DEPTH}) exceeded."),
        ));
        if let TokenKind::Symbol(sym) = self.current().kind
            && let Some(close) = sym.matching_close()
        {
            self.advance();
            let mut stack = vec![close];
            while !self.is_eof() && !stack.is_empty() {
                if let TokenKind::Symbol(s) = self.current().kind {
                    if let Some(c) = s.matching_close() {
                        stack.push(c);
                    } else if s.is_closing_delimiter()
                        && let Some(idx) = stack.iter().rposition(|&c| c == s)
                    {
                        stack.truncate(idx);
                    }
                }
                self.advance();
            }
        } else {
            let skipped = self.take_until(&[
                Symbol::Semicolon,
                Symbol::RBrace,
                Symbol::RParen,
                Symbol::RBracket,
                Symbol::Comma,
            ]);
            if skipped.is_empty() && !self.is_eof() {
                self.advance();
            }
        }
        Expr::Error(span)
    }

    /// Consume tokens until a terminator in `terminators` is encountered at
    /// nesting depth 0 (or an unmatched closing delimiter that is itself in
    /// `terminators`).
    fn take_until(&mut self, terminators: &[Symbol]) -> Vec<Token> {
        let mut skipped = Vec::new();
        let mut expected_closes: Vec<Symbol> = Vec::new();

        while !self.is_eof() {
            if let TokenKind::Symbol(sym) = self.current().kind {
                if expected_closes.is_empty() && terminators.contains(&sym) {
                    break;
                }
                if let Some(close) = sym.matching_close() {
                    expected_closes.push(close);
                } else if sym.is_closing_delimiter() {
                    if let Some(match_idx) = expected_closes.iter().rposition(|&c| c == sym) {
                        expected_closes.truncate(match_idx);
                    } else if terminators.contains(&sym) {
                        break;
                    }
                }
            }
            skipped.push(self.advance());
        }

        skipped
    }

    fn comma_separate_until(
        &mut self,
        end: Symbol,
        take_end: bool,
        mut callback: impl FnMut(&mut Self),
    ) {
        while !self.is_symbol(end) && !self.is_eof() {
            let before = self.pos;
            callback(self);
            let skipped = self.take_until(&[Symbol::Comma, end]);
            if let Some(first) = skipped.first() {
                self.unexpected_token(first, &format!("`,` or `{end}`"));
            }
            let took_comma = self.take_if_symbol(Symbol::Comma);
            if self.pos == before && !took_comma && !self.is_symbol(end) && !self.is_eof() {
                self.advance();
            }
        }
        self.require_symbol_opt_consume(end, take_end);
    }

    fn is_at_top_level_start(&self) -> bool {
        match self.current().kind {
            TokenKind::Eof | TokenKind::Symbol(Symbol::At) => true,
            TokenKind::Keyword(kw) => matches!(
                kw,
                Keyword::Module
                    | Keyword::Let
                    | Keyword::Pub
                    | Keyword::Import
                    | Keyword::Enum
                    | Keyword::Struct
                    | Keyword::Union
                    | Keyword::Interface
            ),
            _ => false,
        }
    }

    fn parse_top_level_modifiers(&mut self) -> (Option<Span>, Option<Span>) {
        let mut top_span: Option<Span> = None;
        let mut pub_span: Option<Span> = None;

        loop {
            if self.take_if_symbol(Symbol::At) {
                let at_span = self.prev_span();
                if let Some(name) = self.take_if_ident() {
                    let full_span = at_span.merge(name.span);
                    if name.name == "top" {
                        if let Some(prev) = top_span {
                            self.diagnostics.push(
                                Diagnostic::error(
                                    "duplicate_modifier",
                                    full_span,
                                    "The modifier `@top` cannot be specified more than once.",
                                )
                                .with_related(prev, "first `@top` modifier here"),
                            );
                        } else {
                            top_span = Some(full_span);
                        }
                    } else {
                        self.diagnostics.push(Diagnostic::error(
                            "unknown_annotation",
                            full_span,
                            format!("The annotation `@{}` is not recognized.", name.name),
                        ));
                    }
                } else {
                    self.unexpected("annotation name");
                    if !self.is_at_top_level_start() {
                        self.advance();
                    }
                }
            } else if self.take_if_keyword(Keyword::Pub) {
                let span = self.prev_span();
                if let Some(prev) = pub_span {
                    self.diagnostics.push(
                        Diagnostic::error(
                            "duplicate_modifier",
                            span,
                            "The modifier `pub` cannot be specified more than once.",
                        )
                        .with_related(prev, "first `pub` modifier here"),
                    );
                } else {
                    pub_span = Some(span);
                }
            } else {
                break;
            }
        }

        (top_span, pub_span)
    }

    pub(crate) fn parse_source_file(&mut self) -> SourceFileAst {
        let mut imports = Vec::new();
        let mut items = Vec::new();
        let mut seen_names: HashMap<String, Span> = HashMap::new();

        while !self.is_eof() && !self.completion_found() {
            let before = self.pos;
            let item_start = self.current().span;
            let (top_span, pub_span) = self.parse_top_level_modifiers();
            let is_public = pub_span.is_some();

            match self.peek_keyword() {
                Some(Keyword::Let) => {
                    self.advance();
                    if let Some(ts) = top_span {
                        self.diagnostics.push(Diagnostic::error(
                            "invalid_annotation",
                            ts,
                            "`@top` requires a module.",
                        ));
                    }
                    if let Some(name) = self.take_ident()
                        && self.require_operator(Operator::Assign)
                    {
                        let expr = self.parse_expression();
                        self.require_symbol(Symbol::Semicolon);
                        let decl = crate::BindingDecl {
                            name,
                            expr,
                            is_public,
                            span: self.span_from(item_start),
                        };
                        self.register_item(
                            &mut items,
                            &mut seen_names,
                            TopLevelItem::Binding(decl),
                        );
                    }
                }
                Some(Keyword::Import) => {
                    if let Some(ts) = top_span {
                        self.diagnostics.push(Diagnostic::error(
                            "invalid_annotation",
                            ts,
                            "`@top` annotation is only valid on `module` declarations.",
                        ));
                    }
                    if let Some(imp) = self.parse_import(is_public, item_start) {
                        imports.push(imp);
                    }
                }
                Some(Keyword::Enum) => {
                    if let Some(ts) = top_span {
                        self.diagnostics.push(Diagnostic::error(
                            "invalid_annotation",
                            ts,
                            "`@top` annotation is only valid on `module` declarations.",
                        ));
                    }
                    if let Some(decl) = self.parse_enum(is_public, item_start) {
                        self.register_item(&mut items, &mut seen_names, TopLevelItem::Enum(decl));
                    }
                }
                Some(Keyword::Struct) => {
                    if let Some(ts) = top_span {
                        self.diagnostics.push(Diagnostic::error(
                            "invalid_annotation",
                            ts,
                            "`@top` annotation is only valid on `module` declarations.",
                        ));
                    }
                    if let Some(decl) = self.parse_struct(is_public, item_start) {
                        self.register_item(&mut items, &mut seen_names, TopLevelItem::Struct(decl));
                    }
                }
                Some(Keyword::Union) => {
                    if let Some(ts) = top_span {
                        self.diagnostics.push(Diagnostic::error(
                            "invalid_annotation",
                            ts,
                            "`@top` annotation is only valid on `module` declarations.",
                        ));
                    }
                    if let Some(decl) = self.parse_union(is_public, item_start) {
                        self.register_item(&mut items, &mut seen_names, TopLevelItem::Union(decl));
                    }
                }
                Some(Keyword::Interface) => {
                    if let Some(ts) = top_span {
                        self.diagnostics.push(Diagnostic::error(
                            "invalid_annotation",
                            ts,
                            "`@top` annotation is only valid on `module` declarations.",
                        ));
                    }
                    if let Some(decl) = self.parse_interface(is_public, item_start) {
                        self.register_item(
                            &mut items,
                            &mut seen_names,
                            TopLevelItem::Interface(decl),
                        );
                    }
                }
                Some(Keyword::Module) => {
                    if let Some(decl) =
                        self.parse_module(top_span.is_some(), is_public, item_start)
                    {
                        self.register_item(&mut items, &mut seen_names, TopLevelItem::Module(decl));
                    }
                }
                _ => {
                    let expected = if top_span.is_some() {
                        "`module`"
                    } else {
                        "top-level declaration"
                    };
                    self.unexpected(expected);
                    if !self.is_eof() {
                        self.advance();
                        while !self.is_at_top_level_start() {
                            self.advance();
                        }
                    }
                }
            }

            if self.pos == before && !self.is_eof() {
                self.advance();
            }
        }

        SourceFileAst {
            file: self.file,
            imports,
            items,
        }
    }

    fn register_item(
        &mut self,
        items: &mut Vec<TopLevelItem>,
        seen_names: &mut HashMap<String, Span>,
        item: TopLevelItem,
    ) {
        let name = item.name().name.clone();
        let name_span = item.name().span;
        if let Some(&first_span) = seen_names.get(&name) {
            self.diagnostics.push(
                Diagnostic::error(
                    "duplicate_name",
                    name_span,
                    format!("The name `{name}` has already been declared in this file."),
                )
                .with_related(first_span, "first declared here"),
            );
        } else {
            seen_names.insert(name, name_span);
            items.push(item);
        }
    }

    fn parse_import_item(&mut self, symbol: Ident) -> ImportItem {
        let mut alias = None;
        if self.take_if_keyword(Keyword::As) {
            alias = self.take_ident();
        } else if self
            .current_cursor_ident_prefix()
            .is_some_and(|prefix| "as".starts_with(prefix))
        {
            self.record_completion(CompletionContext::ImportAfterItem);
        }
        let span = match &alias {
            Some(a) => symbol.span.merge(a.span),
            None => symbol.span,
        };
        ImportItem {
            symbol,
            alias,
            span,
        }
    }

    fn parse_import(&mut self, is_public: bool, start: Span) -> Option<ImportDecl> {
        let decl = self.parse_import_inner(is_public, start);
        self.finish_import_completion(self.span_from(start));
        decl
    }

    fn parse_import_inner(&mut self, is_public: bool, start: Span) -> Option<ImportDecl> {
        if !self.take_if_keyword(Keyword::Import) {
            return None;
        }

        let Some(first_seg) = self.take_ident() else {
            self.recover_import();
            return None;
        };
        if self.is_cursor_ident(&first_seg) {
            self.record_completion(CompletionContext::ImportPath {
                segments: Vec::new(),
            });
            return None;
        }

        let mut segments = vec![first_seg];
        let mut items = Vec::new();
        let mut parsed_group = false;
        let mut group_span = None;

        while self.take_if_symbol(Symbol::DoubleColon) {
            if self.take_if_symbol(Symbol::LBrace) {
                let brace_start = self.prev_span();
                parsed_group = true;
                let mut cursor_in_group = false;
                self.comma_separate_until(Symbol::RBrace, true, |p| {
                    if let Some(sym) = p.take_ident() {
                        if p.is_cursor_ident(&sym) {
                            cursor_in_group = true;
                        } else {
                            let item = p.parse_import_item(sym);
                            items.push(item);
                        }
                    }
                });
                if cursor_in_group {
                    self.record_completion(CompletionContext::ImportGroupItem {
                        segments: segments.iter().map(|s| s.name.clone()).collect(),
                        already_imported: items.iter().map(|it| it.symbol.name.clone()).collect(),
                    });
                }
                group_span = Some(self.span_from(brace_start));
                break;
            } else {
                let Some(next_seg) = self.take_ident() else {
                    self.recover_import();
                    return None;
                };
                if self.is_cursor_ident(&next_seg) {
                    self.record_completion(CompletionContext::ImportPath {
                        segments: segments.iter().map(|s| s.name.clone()).collect(),
                    });
                    return None;
                }
                segments.push(next_seg);
            }
        }

        if !parsed_group {
            if segments.len() < 2 {
                self.unexpected("`::`");
                self.recover_import();
                return None;
            }
            let symbol = segments.pop().expect("len >= 2");
            items.push(self.parse_import_item(symbol));
        }

        if !self.require_symbol(Symbol::Semicolon) {
            self.recover_import();
        }

        if parsed_group && items.is_empty() {
            self.diagnostics.push(Diagnostic::error(
                "empty_import_group",
                group_span.unwrap_or_else(|| self.span_from(start)),
                "An import group must contain at least one symbol.",
            ));
            return None;
        }

        let path_span = segments
            .first()
            .unwrap()
            .span
            .merge(segments.last().unwrap().span);

        Some(ImportDecl {
            is_public,
            module_path: segments,
            path_span,
            items,
            span: self.span_from(start),
        })
    }

    fn recover_import(&mut self) {
        while !self.is_at_top_level_start() {
            if self.take_if_symbol(Symbol::Semicolon) {
                break;
            }
            self.advance();
        }
    }

    fn parse_enum(&mut self, is_public: bool, start: Span) -> Option<EnumDecl> {
        if !self.take_if_keyword(Keyword::Enum) {
            return None;
        }
        let name = self.take_ident()?;

        let mut variants = Vec::new();
        let mut seen: HashMap<String, Span> = HashMap::new();

        if self.require_symbol(Symbol::LBrace) {
            self.comma_separate_until(Symbol::RBrace, true, |p| {
                let Some(vname) = p.take_ident() else {
                    return;
                };
                if p.require_operator(Operator::Assign)
                    && let Some((value, value_span)) = p.take_number()
                {
                    if let Some(&first_span) = seen.get(&vname.name) {
                        p.diagnostics.push(
                            Diagnostic::error(
                                "duplicate_member",
                                vname.span,
                                format!("The enum value `{}` has already been declared.", vname.name),
                            )
                            .with_related(first_span, "first declared here"),
                        );
                    } else {
                        let span = vname.span.merge(value_span);
                        seen.insert(vname.name.clone(), vname.span);
                        variants.push(EnumVariant {
                            name: vname,
                            value,
                            value_span,
                            span,
                        });
                    }
                }
            });
        }

        Some(EnumDecl {
            is_public,
            name,
            variants,
            span: self.span_from(start),
        })
    }

    fn parse_union(&mut self, is_public: bool, start: Span) -> Option<UnionDecl> {
        if !self.take_if_keyword(Keyword::Union) {
            return None;
        }
        let name = self.take_ident()?;
        let params = self.parse_param_block();

        let mut variants = Vec::new();
        let mut seen: HashMap<String, Span> = HashMap::new();

        if self.require_symbol(Symbol::LBrace) {
            self.comma_separate_until(Symbol::RBrace, true, |p| {
                let mut reset_attr = None;
                if p.take_if_symbol(Symbol::At) {
                    let at = p.prev_span();
                    if let Some(attr) = p.take_ident() {
                        let span = at.merge(attr.span);
                        if attr.name == "reset" {
                            reset_attr = Some(span);
                        } else {
                            p.diagnostics.push(Diagnostic::error(
                                "unknown_annotation",
                                span,
                                format!("The annotation `@{}` is not recognized on a union variant.", attr.name),
                            ));
                        }
                    }
                }
                let Some(vname) = p.take_ident() else {
                    return;
                };
                let payload = if p.take_if_symbol(Symbol::LParen) {
                    let ty = p.parse_expression();
                    p.require_symbol(Symbol::RParen);
                    Some(ty)
                } else {
                    None
                };
                let vspan = p.span_from(vname.span);
                if let Some(&first_span) = seen.get(&vname.name) {
                    p.diagnostics.push(
                        Diagnostic::error(
                            "duplicate_member",
                            vname.span,
                            format!(
                                "The union variant `{}` has already been declared.",
                                vname.name
                            ),
                        )
                        .with_related(first_span, "first declared here"),
                    );
                } else {
                    seen.insert(vname.name.clone(), vname.span);
                    variants.push(UnionVariant {
                        name: vname,
                        payload,
                        reset_attr,
                        span: vspan,
                    });
                }
            });
        }

        Some(UnionDecl {
            is_public,
            name,
            params,
            variants,
            span: self.span_from(start),
        })
    }

    fn parse_struct(&mut self, is_public: bool, start: Span) -> Option<StructDecl> {
        if !self.take_if_keyword(Keyword::Struct) {
            return None;
        }
        let name = self.take_ident()?;
        let params = self.parse_param_block();

        let mut fields = Vec::new();
        let mut getters = Vec::new();
        let mut seen: HashMap<String, Span> = HashMap::new();

        if self.require_symbol(Symbol::LBrace) {
            self.comma_separate_until(Symbol::RBrace, true, |p| {
                if p.take_if_keyword(Keyword::Get) {
                    let gstart = p.prev_span();
                    let gname = p.take_ident();
                    let ty = if p.take_if_symbol(Symbol::Colon) {
                        let ty = p.parse_expression();
                        p.check_type_expr_completion(&ty);
                        Some(ty)
                    } else {
                        None
                    };
                    p.require_symbol(Symbol::FatArrow);
                    let body = p.parse_expression();
                    if let Some(gname) = gname {
                        let gspan = p.span_from(gstart);
                        if let Some(&first_span) = seen.get(&gname.name) {
                            p.diagnostics.push(
                                Diagnostic::error(
                                    "duplicate_member",
                                    gname.span,
                                    format!(
                                        "The struct member `{}` has already been declared.",
                                        gname.name
                                    ),
                                )
                                .with_related(first_span, "first declared here"),
                            );
                        } else {
                            seen.insert(gname.name.clone(), gname.span);
                            getters.push(StructGetter {
                                name: gname,
                                ty,
                                body,
                                span: gspan,
                            });
                        }
                    }
                    return;
                }

                let Some(fname) = p.take_ident() else {
                    return;
                };
                let ty = if p.take_if_symbol(Symbol::Colon) {
                    let ty = p.parse_expression();
                    p.check_type_expr_completion(&ty);
                    Some(ty)
                } else {
                    None
                };
                let fspan = p.span_from(fname.span);
                if let Some(&first_span) = seen.get(&fname.name) {
                    p.diagnostics.push(
                        Diagnostic::error(
                            "duplicate_member",
                            fname.span,
                            format!(
                                "The struct member `{}` has already been declared.",
                                fname.name
                            ),
                        )
                        .with_related(first_span, "first declared here"),
                    );
                } else {
                    seen.insert(fname.name.clone(), fname.span);
                    fields.push(StructField {
                        name: fname,
                        ty,
                        span: fspan,
                    });
                }
            });
        }

        Some(StructDecl {
            is_public,
            name,
            params,
            fields,
            getters,
            span: self.span_from(start),
        })
    }

    fn parse_interface(&mut self, is_public: bool, start: Span) -> Option<InterfaceDecl> {
        if !self.take_if_keyword(Keyword::Interface) {
            return None;
        }
        let name = self.take_ident()?;
        let params = self.parse_param_block();

        let mut items = Vec::new();
        let mut seen: HashMap<String, Span> = HashMap::new();

        if !self.require_symbol(Symbol::LBrace) {
            return None;
        }

        while !self.is_eof() && !self.is_symbol(Symbol::RBrace) {
            if self.take_if_symbol(Symbol::Semicolon) {
                continue;
            }
            let item_start = self.current().span;
            let start_pos = self.pos;

            if self.take_if_keyword(Keyword::Let) {
                if let Some(lname) = self.take_ident() {
                    let expr = if self.require_operator(Operator::Assign) {
                        Some(self.parse_expression())
                    } else {
                        None
                    };
                    let lspan = self.span_from(item_start);
                    if !self.require_symbol(Symbol::Semicolon) {
                        self.take_if_symbol(Symbol::Comma);
                    }
                    if let Some(expr) = expr {
                        if let Some(&first_span) = seen.get(&lname.name) {
                            self.diagnostics.push(
                                Diagnostic::error(
                                    "duplicate_member",
                                    lname.span,
                                    format!(
                                        "The interface member `{}` has already been declared.",
                                        lname.name
                                    ),
                                )
                                .with_related(first_span, "first declared here"),
                            );
                        } else {
                            seen.insert(lname.name.clone(), lname.span);
                            items.push(InterfaceItem::Let {
                                name: lname,
                                expr,
                                span: lspan,
                            });
                        }
                    }
                } else {
                    self.take_until(&[Symbol::Semicolon, Symbol::RBrace]);
                    self.take_if_symbol(Symbol::Semicolon);
                }
                continue;
            }

            let is_output = self.take_if_keyword(Keyword::Output);
            if !is_output && !self.take_if_keyword(Keyword::Input) {
                self.unexpected("`input`, `output`, or `let`");
                self.take_until(&[Symbol::Semicolon, Symbol::RBrace]);
                self.take_if_symbol(Symbol::Semicolon);
                if self.pos == start_pos {
                    self.advance();
                }
                continue;
            }
            let Some(fname) = self.take_ident() else {
                self.take_until(&[Symbol::Semicolon, Symbol::RBrace]);
                self.take_if_symbol(Symbol::Semicolon);
                continue;
            };
            let timing = self.parse_timing_expr();
            let ty = if self.take_if_symbol(Symbol::Colon) {
                let ty = self.parse_expression();
                self.check_type_expr_completion(&ty);
                Some(ty)
            } else {
                None
            };
            let fspan = self.span_from(item_start);
            if !self.require_symbol(Symbol::Semicolon) {
                self.take_if_symbol(Symbol::Comma);
            }
            if let Some(&first_span) = seen.get(&fname.name) {
                self.diagnostics.push(
                    Diagnostic::error(
                        "duplicate_member",
                        fname.span,
                        format!(
                            "The interface field `{}` has already been declared.",
                            fname.name
                        ),
                    )
                    .with_related(first_span, "first declared here"),
                );
            } else {
                seen.insert(fname.name.clone(), fname.span);
                items.push(InterfaceItem::Field(InterfaceField {
                    is_output,
                    name: fname,
                    timing,
                    ty,
                    span: fspan,
                }));
            }
        }
        self.require_symbol(Symbol::RBrace);

        Some(InterfaceDecl {
            is_public,
            name,
            params,
            items,
            span: self.span_from(start),
        })
    }

    fn parse_module(&mut self, is_top: bool, is_public: bool, start: Span) -> Option<ModuleDecl> {
        if !self.take_if_keyword(Keyword::Module) {
            return None;
        }

        let name = self.take_ident();
        let params = self.parse_param_block();

        let mut io = Vec::new();
        if self.require_symbol(Symbol::LBrace) {
            while !self.is_eof() && !self.is_symbol(Symbol::RBrace) {
                if self.take_if_symbol(Symbol::Semicolon) {
                    continue;
                }
                let start_pos = self.pos;
                if let Some(entry) = self.parse_module_io(true) {
                    io.push(entry);
                    if !self.require_symbol(Symbol::Semicolon) {
                        self.take_if_symbol(Symbol::Comma);
                    }
                } else {
                    self.take_until(&[Symbol::Semicolon, Symbol::RBrace]);
                    self.take_if_symbol(Symbol::Semicolon);
                    if self.pos == start_pos {
                        self.advance();
                    }
                }
            }
            self.require_symbol(Symbol::RBrace);
        } else {
            return None;
        }

        let body_expr = self.parse_expression();
        match body_expr {
            Expr::Block(mut block) => {
                if let Some(tail) = block.tail.take() {
                    if matches!(tail.as_ref(), Expr::If { .. }) {
                        let span = tail.span();
                        block.stmts.push(Stmt::ExprStmt { expr: *tail, span });
                    } else {
                        self.diagnostics.push(Diagnostic::error(
                            "trailing_expression_in_module_body",
                            tail.span(),
                            "A module body cannot have a trailing (return) expression.",
                        ));
                    }
                }
                let name = name?;
                Some(ModuleDecl {
                    is_top,
                    is_public,
                    name,
                    params,
                    io,
                    body: block,
                    span: self.span_from(start),
                })
            }
            other => {
                self.diagnostics.push(Diagnostic::error(
                    "missing_module_body",
                    other.span(),
                    "A module must have a body.",
                ));
                None
            }
        }
    }

    fn parse_module_io(&mut self, allow_let: bool) -> Option<ModuleIo> {
        let io_start = self.current().span;
        match self.peek_keyword() {
            Some(Keyword::Let) if allow_let => {
                self.advance();
                let name = self.take_ident()?;
                let expr = if self.require_operator(Operator::Assign) {
                    Some(self.parse_expression())
                } else {
                    None
                };
                let expr = expr?;
                Some(ModuleIo::Let {
                    name,
                    expr,
                    span: self.span_from(io_start),
                })
            }
            Some(Keyword::Input | Keyword::Output) => {
                let is_output = self.peek_keyword() == Some(Keyword::Output);
                self.advance();
                let is_reg = self.take_if_keyword(Keyword::Reg);
                if is_reg && !is_output {
                    self.diagnostics.push(Diagnostic::error(
                        "input_reg",
                        self.prev_span(),
                        "Only outputs can be registers: `output reg`.",
                    ));
                }
                let name = self.take_ident()?;
                let timing = self.parse_timing_expr();
                let ty = if self.take_if_symbol(Symbol::Colon) {
                    let ty = self.parse_expression_opts(false, true, None);
                    self.check_type_expr_completion(&ty);
                    Some(ty)
                } else {
                    None
                };
                let reg = if is_reg {
                    Some(self.parse_reg_reset())
                } else {
                    None
                };
                Some(ModuleIo::Port {
                    is_output,
                    name,
                    timing,
                    ty,
                    reg: if is_output { reg } else { None },
                    span: self.span_from(io_start),
                })
            }
            Some(Keyword::Consumes | Keyword::Provides) => {
                let is_consumer = self.peek_keyword() == Some(Keyword::Consumes);
                self.advance();
                let name = self.take_ident()?;
                self.require_symbol(Symbol::Colon);
                let ty = self.parse_expression();
                self.check_type_expr_completion(&ty);
                Some(ModuleIo::Interface {
                    is_consumer,
                    name,
                    ty,
                    span: self.span_from(io_start),
                })
            }
            _ => {
                let expected = if allow_let {
                    "IO declaration (`input`, `output`, `provides`, `consumes`, or `let`)"
                } else {
                    "IO declaration (`input`, `output`, `provides`, or `consumes`)"
                };
                self.unexpected(expected);
                self.advance();
                None
            }
        }
    }

    fn parse_timing_expr(&mut self) -> TimingExpr {
        let start = self.current().span;
        if self.take_if_symbol(Symbol::LParen) {
            if self.take_if_operator(Operator::Mul) {
                self.require_symbol(Symbol::RParen);
                let span = self.span_from(start);
                self.diagnostics.push(Diagnostic::error(
                    "removed_dynamic_star",
                    span,
                    "`(*)` has been removed: write `(Dynamic(c))`, where `c` is the clock the value changes on.",
                ));
                TimingExpr::SingleCycle {
                    expr: Box::new(Expr::Error(span)),
                    span,
                }
            } else {
                let expr = self.parse_expression();
                self.require_symbol(Symbol::RParen);
                TimingExpr::SingleCycle {
                    expr: Box::new(expr),
                    span: self.span_from(start),
                }
            }
        } else {
            TimingExpr::Constant(Span::point(self.file, self.prev_span().end))
        }
    }

    fn parse_param_block(&mut self) -> ParamBlock {
        let start = self.current().span;
        let mut consumed = false;
        let mut params = Vec::new();

        if self.take_if_symbol(Symbol::LParen) {
            consumed = true;
            self.comma_separate_until(Symbol::RParen, true, |p| {
                let Some(param_name) = p.take_ident() else {
                    return;
                };
                if p.take_if_symbol(Symbol::Colon) {
                    if let Some(param_ty) = p.take_ident() {
                        if p.is_cursor_ident(&param_ty) {
                            p.record_completion(CompletionContext::TypeAnnotation);
                        }
                        let mut ty_args = Vec::new();
                        if p.take_if_symbol(Symbol::LParen) {
                            p.comma_separate_until(Symbol::RParen, true, |p2| {
                                ty_args.push(p2.parse_call_arg());
                            });
                        }
                        let span = param_name.span.merge(p.prev_span());
                        params.push(ParamDecl {
                            name: param_name,
                            ty: param_ty,
                            ty_args,
                            span,
                        });
                    }
                } else {
                    p.diagnostics.push(Diagnostic::error(
                        "missing_type_parameter",
                        param_name.span,
                        "Parameter declaration is missing a `: Type` annotation.",
                    ));
                }
            });
        }

        let mut invariants = Vec::new();
        if self.take_if_keyword(Keyword::Where) {
            consumed = true;
            self.comma_separate_until(Symbol::LBrace, false, |p| {
                invariants.push(p.parse_expression_opts(true, false, None));
            });
        }

        let span = if consumed {
            self.span_from(start)
        } else {
            Span::point(self.file, self.prev_span().end)
        };

        ParamBlock {
            params,
            invariants,
            span,
        }
    }

    fn parse_keyword_stmt(&mut self) -> Option<Stmt> {
        let start = self.current().span;
        match self.peek_keyword()? {
            Keyword::Logic => {
                self.advance();
                let name = self.take_ident()?;
                let timing = self.parse_timing_expr();
                let ty = if self.take_if_symbol(Symbol::Colon) {
                    let ty = self.parse_expression_opts(false, true, None);
                    self.check_type_expr_completion(&ty);
                    Some(ty)
                } else {
                    None
                };
                let init = if self.take_if_operator(Operator::Assign) {
                    Some(self.parse_expression())
                } else {
                    None
                };
                self.require_symbol(Symbol::Semicolon);
                Some(Stmt::LogicDecl {
                    name,
                    timing,
                    ty,
                    init,
                    span: self.span_from(start),
                })
            }
            Keyword::Reg => {
                self.advance();
                let name = self.take_ident()?;
                let timing = self.parse_timing_expr();
                let ty = if self.take_if_symbol(Symbol::Colon) {
                    let ty = self.parse_expression_opts(false, true, None);
                    self.check_type_expr_completion(&ty);
                    Some(ty)
                } else {
                    None
                };
                let reset = self.parse_reg_reset();
                self.require_symbol(Symbol::Semicolon);
                Some(Stmt::RegDecl {
                    name,
                    timing,
                    ty,
                    reset,
                    span: self.span_from(start),
                })
            }
            Keyword::Assign => {
                self.advance();
                let expr = self.parse_expression();
                let body = match expr {
                    Expr::Block(block) => AssignBody::Block(block),
                    other => {
                        self.require_symbol(Symbol::Semicolon);
                        AssignBody::Expr(other)
                    }
                };
                Some(Stmt::Assign {
                    body,
                    span: self.span_from(start),
                })
            }
            Keyword::Comb => {
                self.advance();
                let body = self.parse_expression();
                if !matches!(body, Expr::Block(_)) {
                    self.require_symbol(Symbol::Semicolon);
                }
                Some(Stmt::Comb {
                    body,
                    span: self.span_from(start),
                })
            }
            Keyword::Seq => {
                self.advance();
                let clock = if matches!(self.current().kind, TokenKind::Symbol(Symbol::LBrace)) {
                    let span = Span::point(self.file, self.prev_span().end);
                    self.diagnostics.push(Diagnostic::error(
                        "seq_missing_clock",
                        self.prev_span(),
                        "`seq` needs a clock: write `seq t.clock { ... }` or `seq clk { ... }`.",
                    ));
                    Expr::Error(span)
                } else {
                    self.parse_expression_opts(true, true, None)
                };
                let body = self.parse_expression();
                if !matches!(body, Expr::Block(_)) {
                    self.require_symbol(Symbol::Semicolon);
                }
                Some(Stmt::Seq {
                    clock,
                    body,
                    span: self.span_from(start),
                })
            }
            Keyword::Mod => {
                self.advance();
                let Some(name) = self.take_ident() else {
                    self.take_until(&[Symbol::Semicolon, Symbol::RBrace]);
                    return None;
                };
                self.require_operator(Operator::Assign);
                let expr = self.parse_expression();
                self.require_symbol(Symbol::Semicolon);
                Some(Stmt::ModInst {
                    name,
                    expr,
                    span: self.span_from(start),
                })
            }
            Keyword::Let => {
                self.advance();
                let name = self.take_ident()?;
                let expr = if self.require_operator(Operator::Assign) {
                    Some(self.parse_expression())
                } else {
                    None
                };
                self.require_symbol(Symbol::Semicolon);
                let expr = expr?;
                Some(Stmt::Let {
                    name,
                    expr,
                    span: self.span_from(start),
                })
            }
            Keyword::For => {
                self.advance();
                let Some(var) = self.take_ident() else {
                    self.take_until(&[Symbol::Semicolon, Symbol::RBrace]);
                    return None;
                };
                if matches!(&self.current().kind, TokenKind::Ident(s) if s == "in") {
                    self.advance();
                } else {
                    self.unexpected("`in`");
                }
                let iter = self.parse_expression_opts(true, true, None);
                let body = if self.require_symbol(Symbol::LBrace) {
                    let lbrace = self.prev_span();
                    self.parse_block(lbrace)
                } else {
                    BlockExpr {
                        stmts: Vec::new(),
                        tail: None,
                        span: self.prev_span(),
                    }
                };
                Some(Stmt::For {
                    var,
                    iter,
                    body,
                    span: self.span_from(start),
                })
            }
            _ => None,
        }
    }

    fn is_stmt_keyword(&self) -> bool {
        matches!(
            self.peek_keyword(),
            Some(
                Keyword::Logic
                    | Keyword::Reg
                    | Keyword::Assign
                    | Keyword::Comb
                    | Keyword::Seq
                    | Keyword::Mod
                    | Keyword::Let
                    | Keyword::For
            )
        )
    }

    /// Parses the optional reset part of a register declaration: `= v`, `noreset`, or nothing.
    fn parse_reg_reset(&mut self) -> RegReset {
        if self.take_if_operator(Operator::Assign) {
            RegReset::Value(self.parse_expression())
        } else if matches!(&self.current().kind, TokenKind::Ident(n) if n == "noreset") {
            RegReset::NoReset(self.advance().span)
        } else {
            RegReset::Default
        }
    }

    /// Parses one call argument: `expr` or a named `name: expr`.
    fn parse_call_arg(&mut self) -> Expr {
        if matches!(self.current().kind, TokenKind::Ident(_))
            && matches!(self.peek_kind(1), TokenKind::Symbol(Symbol::Colon))
            && let Some(name) = self.take_if_ident()
        {
            self.advance();
            let value = self.parse_expression();
            let span = name.span.merge(value.span());
            return Expr::NamedArg {
                name,
                value: Box::new(value),
                span,
            };
        }
        self.parse_expression()
    }

    fn parse_block(&mut self, start_span: Span) -> BlockExpr {
        let mut stmts = Vec::new();
        while !self.take_if_symbol(Symbol::RBrace) {
            if self.is_eof() {
                self.unexpected("`}`");
                return BlockExpr {
                    stmts,
                    tail: None,
                    span: self.span_from(start_span),
                };
            }
            let before = self.pos;
            if self.is_stmt_keyword() {
                if let Some(stmt) = self.parse_keyword_stmt() {
                    stmts.push(stmt);
                }
            } else {
                let expr = self.parse_expression();
                if self.take_if_symbol(Symbol::RBrace) {
                    return BlockExpr {
                        stmts,
                        tail: Some(Box::new(expr)),
                        span: self.span_from(start_span),
                    };
                }
                let stmt_span = if is_block_ended_if(&expr) {
                    if self.take_if_symbol(Symbol::Semicolon) {
                        expr.span().merge(self.prev_span())
                    } else {
                        expr.span()
                    }
                } else {
                    self.require_symbol(Symbol::Semicolon);
                    expr.span().merge(self.prev_span())
                };
                stmts.push(Stmt::ExprStmt {
                    expr,
                    span: stmt_span,
                });
            }
            if self.pos == before && !self.is_eof() {
                self.advance();
            }
        }
        BlockExpr {
            stmts,
            tail: None,
            span: self.span_from(start_span),
        }
    }

    #[inline(always)]
    fn parse_expression(&mut self) -> Expr {
        self.parse_expression_opts(false, false, None)
    }

    fn parse_expression_opts(
        &mut self,
        stop_at_brace: bool,
        stop_at_assign: bool,
        prev_op: Option<Operator>,
    ) -> Expr {
        if self.depth >= MAX_PARSE_DEPTH {
            return self.handle_depth_exceeded();
        }
        self.depth += 1;

        let mut left = self.parse_inner_expression(stop_at_brace);

        while let Some(op) = self.current_operator() {
            if op.is_unary_only() {
                break;
            }
            if stop_at_assign && op == Operator::Assign {
                break;
            }

            let prec = match prev_op {
                Some(prev) => compare_precedence(prev, op),
                None => Precedence::Right,
            };

            if prec == Precedence::Left {
                break;
            }

            self.advance();
            let right = self.parse_expression_opts(stop_at_brace, stop_at_assign, Some(op));
            left = self.build_binary_or_assign(left, op, right, prec, prev_op);
        }

        // Ternary `cond ? then_expr : else_expr`
        if (prev_op.is_none() || prev_op == Some(Operator::Assign))
            && self.take_if_symbol(Symbol::Question)
        {
            left = self.parse_ternary_tail(left, stop_at_brace, stop_at_assign);
        }

        self.depth -= 1;
        left
    }

    #[inline(never)]
    fn build_binary_or_assign(
        &mut self,
        left: Expr,
        op: Operator,
        right: Expr,
        prec: Precedence,
        prev_op: Option<Operator>,
    ) -> Expr {
        let span = left.span().merge(right.span());
        let expr = if op == Operator::Assign {
            Expr::Assign {
                lhs: Box::new(left),
                rhs: Box::new(right),
                span,
            }
        } else if matches!(op, Operator::Range | Operator::RangeInclusive) {
            Expr::Range {
                start: Box::new(left),
                end: Box::new(right),
                inclusive: op == Operator::RangeInclusive,
                span,
            }
        } else {
            Expr::Binary {
                op,
                lhs: Box::new(left),
                rhs: Box::new(right),
                span,
            }
        };

        if prec == Precedence::Ambiguous {
            let msg = match prev_op {
                Some(prev) => format!(
                    "Precedence between `{prev}` and `{op}` is ambiguous; use parentheses to clarify."
                ),
                None => format!("The operator `{op}` is ambiguous in this context."),
            };
            self.diagnostics.push(Diagnostic::error(
                "ambiguous_operator_precedence",
                expr.span(),
                msg,
            ));
        }

        expr
    }

    #[inline(never)]
    fn parse_ternary_tail(
        &mut self,
        cond: Expr,
        stop_at_brace: bool,
        stop_at_assign: bool,
    ) -> Expr {
        let then_expr = self.parse_expression();
        self.require_symbol(Symbol::Colon);
        let else_expr = self.parse_expression_opts(stop_at_brace, stop_at_assign, None);
        let span = cond.span().merge(else_expr.span());
        Expr::Ternary {
            cond: Box::new(cond),
            then_expr: Box::new(then_expr),
            else_expr: Box::new(else_expr),
            span,
        }
    }

    #[inline(never)]
    fn parse_if_expression(&mut self, first_if_span: Span) -> Expr {
        // Parse `else if` chains iteratively so deeply chained decoders do not
        // exhaust the call stack or hit `MAX_PARSE_DEPTH`.
        let mut branches: Vec<(Span, Expr, Expr, Option<Span>)> = Vec::new();
        let mut current_if_span = first_if_span;
        let final_else = loop {
            let cond = self.parse_expression_opts(true, false, None);
            let then_branch = self.parse_expression();
            if self.take_if_keyword(Keyword::Else) {
                let else_kw_span = self.prev_span();
                branches.push((current_if_span, cond, then_branch, Some(else_kw_span)));
                if self.take_if_keyword(Keyword::If) {
                    current_if_span = self.prev_span();
                    continue;
                }
                break Some(Box::new(self.parse_expression()));
            }
            branches.push((current_if_span, cond, then_branch, None));
            break None;
        };

        let mut current: Option<Box<Expr>> = final_else;
        while let Some((if_span, cond, then_branch, else_span)) = branches.pop() {
            let tail_span = current
                .as_ref()
                .map(|e| e.span())
                .unwrap_or_else(|| then_branch.span());
            let span = if_span.merge(tail_span);
            current = Some(Box::new(Expr::If {
                cond: Box::new(cond),
                then_branch: Box::new(then_branch),
                else_branch: current,
                else_span,
                span,
            }));
        }

        *current.expect("branches always has at least one entry")
    }

    fn parse_inner_expression(&mut self, stop_at_brace: bool) -> Expr {
        let mut ret = if let Some(op) = self.current_operator() {
            self.parse_unary_expression(op, stop_at_brace)
        } else if self.take_if_symbol(Symbol::LParen) {
            let start_span = self.prev_span();
            if self.is_lambda_start() {
                self.parse_lambda_tail(start_span)
            } else if self.take_if_symbol(Symbol::RParen) {
                Expr::Tuple {
                    elements: Vec::new(),
                    span: self.span_from(start_span),
                }
            } else {
                let first = self.parse_expression();
                if self.take_if_symbol(Symbol::Comma) {
                    self.parse_tuple_tail(start_span, first)
                } else {
                    self.require_symbol(Symbol::RParen);
                    Expr::Paren {
                        expr: Box::new(first),
                        span: self.span_from(start_span),
                    }
                }
            }
        } else if self.take_if_symbol(Symbol::Hash) {
            let start_span = self.prev_span();
            return self.parse_logic_fn_tail(start_span);
        } else if self.take_if_symbol(Symbol::LBrace) {
            let start_span = self.prev_span();
            Expr::Block(self.parse_block(start_span))
        } else {
            self.parse_primary_atom()
        };

        // Postfix operations: `[i]`, `.field`, `.{ ... }`, `(args)`, `#(args)`, `{msb:lsb, ...}`
        while self.is_postfix_start(stop_at_brace) {
            ret = self.parse_postfix_step(ret);
        }

        ret
    }

    fn is_postfix_start(&self, stop_at_brace: bool) -> bool {
        match self.current().kind {
            TokenKind::Symbol(
                Symbol::LBracket | Symbol::Dot | Symbol::LParen | Symbol::Hash,
            ) => true,
            TokenKind::Symbol(Symbol::LBrace) => !stop_at_brace,
            _ => false,
        }
    }

    #[inline(never)]
    fn parse_postfix_step(&mut self, ret: Expr) -> Expr {
        if self.take_if_symbol(Symbol::LBracket) {
            let index = self.parse_expression();
            self.require_symbol(Symbol::RBracket);
            let span = ret.span().merge(self.prev_span());
            Expr::Index {
                base: Box::new(ret),
                index: Box::new(index),
                span,
            }
        } else if self.take_if_symbol(Symbol::Dot) {
            let start = ret.span();
            self.parse_field_access(Some(ret), start)
        } else if self.take_if_symbol(Symbol::LParen) {
            let mut args = Vec::new();
            self.comma_separate_until(Symbol::RParen, true, |p| {
                args.push(p.parse_call_arg());
            });
            let span = ret.span().merge(self.prev_span());
            Expr::Call {
                callee: Box::new(ret),
                args,
                span,
            }
        } else if self.take_if_symbol(Symbol::Hash) {
            self.require_symbol(Symbol::LParen);
            let mut args = Vec::new();
            self.comma_separate_until(Symbol::RParen, true, |p| {
                args.push(p.parse_expression());
            });
            let span = ret.span().merge(self.prev_span());
            Expr::LogicCall {
                callee: Box::new(ret),
                args,
                span,
            }
        } else if self.take_if_symbol(Symbol::LBrace) {
            let mut ranges = Vec::new();
            self.comma_separate_until(Symbol::RBrace, true, |p| {
                let msb = p.parse_expression();
                let lsb = if p.take_if_symbol(Symbol::Colon) {
                    Some(p.parse_expression())
                } else {
                    None
                };
                let span = match &lsb {
                    Some(l) => msb.span().merge(l.span()),
                    None => msb.span(),
                };
                ranges.push(BitRange { msb, lsb, span });
            });
            let span = ret.span().merge(self.prev_span());
            Expr::BitSelect {
                base: Box::new(ret),
                ranges,
                span,
            }
        } else {
            ret
        }
    }

    #[inline(never)]
    fn parse_unary_expression(&mut self, op: Operator, stop_at_brace: bool) -> Expr {
        let op_tok = self.advance();
        if op.is_unary() {
            let operand = if self.depth >= MAX_PARSE_DEPTH {
                self.handle_depth_exceeded()
            } else {
                self.depth += 1;
                let inner = self.parse_inner_expression(stop_at_brace);
                self.depth -= 1;
                inner
            };
            let span = op_tok.span.merge(operand.span());
            Expr::Unary {
                op,
                operand: Box::new(operand),
                span,
            }
        } else {
            self.diagnostics.push(Diagnostic::error(
                "invalid_unary_operator",
                op_tok.span,
                format!("The operator `{op}` cannot be used as a unary operator."),
            ));
            if !matches!(
                self.current().kind,
                TokenKind::Eof
                    | TokenKind::Symbol(
                        Symbol::Semicolon
                            | Symbol::Comma
                            | Symbol::RParen
                            | Symbol::RBracket
                            | Symbol::RBrace
                            | Symbol::Colon
                            | Symbol::FatArrow
                    )
            ) {
                let operand = if self.depth >= MAX_PARSE_DEPTH {
                    self.handle_depth_exceeded()
                } else {
                    self.depth += 1;
                    let inner = self.parse_inner_expression(stop_at_brace);
                    self.depth -= 1;
                    inner
                };
                Expr::Error(op_tok.span.merge(operand.span()))
            } else {
                Expr::Error(op_tok.span)
            }
        }
    }

    #[inline(never)]
    fn parse_lambda_tail(&mut self, start_span: Span) -> Expr {
        let mut params = Vec::new();
        self.comma_separate_until(Symbol::RParen, true, |p| {
            if let Some(ident) = p.take_ident() {
                params.push(ident);
            }
        });
        self.require_symbol(Symbol::FatArrow);
        let body = self.parse_expression();
        let span = start_span.merge(body.span());
        Expr::Lambda {
            params,
            body: Box::new(body),
            span,
        }
    }

    #[inline(never)]
    fn parse_tuple_tail(&mut self, start_span: Span, first: Expr) -> Expr {
        let mut elements = vec![first];
        self.comma_separate_until(Symbol::RParen, true, |p| {
            elements.push(p.parse_expression());
        });
        Expr::Tuple {
            elements,
            span: self.span_from(start_span),
        }
    }

    #[inline(never)]
    fn parse_logic_fn_tail(&mut self, start_span: Span) -> Expr {
        let mut assigns = Vec::new();
        if self.take_if_symbol(Symbol::LBracket) {
            self.comma_separate_until(Symbol::RBracket, true, |p| {
                assigns.push(p.parse_expression());
            });
        }
        self.require_symbol(Symbol::LParen);
        let mut inputs = Vec::new();
        self.comma_separate_until(Symbol::RParen, true, |p| {
            if let Some(io) = p.parse_module_io(false) {
                inputs.push(io);
            }
        });
        let output = if self.take_if_symbol(Symbol::Arrow) {
            self.parse_module_io(false).map(Box::new)
        } else {
            None
        };
        self.require_symbol(Symbol::FatArrow);
        let body = self.parse_expression();
        let span = start_span.merge(body.span());
        Expr::LogicFn {
            assigns,
            inputs,
            output,
            body: Box::new(body),
            span,
        }
    }

    #[inline(never)]
    fn parse_primary_atom(&mut self) -> Expr {
        let tok = self.advance();
        match tok.kind {
            TokenKind::Ident(name) => Expr::Ident(Ident::new(name, tok.span)),
            TokenKind::Number(value) => {
                let width = if self.take_if_symbol(Symbol::Hash) {
                    let w = if self.depth >= MAX_PARSE_DEPTH {
                        self.handle_depth_exceeded()
                    } else {
                        self.depth += 1;
                        let inner = self.parse_sized_literal_width();
                        self.depth -= 1;
                        inner
                    };
                    Some(Box::new(w))
                } else {
                    None
                };
                let span = match &width {
                    Some(w) => tok.span.merge(w.span()),
                    None => tok.span,
                };
                Expr::Number { value, width, span }
            }
            TokenKind::String(value) => Expr::BitString {
                value,
                span: tok.span,
            },
            TokenKind::Keyword(Keyword::If) => self.parse_if_expression(tok.span),
            TokenKind::Keyword(Keyword::Case) => self.parse_case_expression(tok.span),
            TokenKind::Keyword(Keyword::Match) => self.parse_match_expression(tok.span),
            TokenKind::Symbol(Symbol::Dot) => self.parse_field_access(None, tok.span),
            TokenKind::Invalid(_) => Expr::Error(tok.span),
            _ => {
                self.unexpected_token(&tok, "expression");
                Expr::Error(tok.span)
            }
        }
    }

    /// Parses the width expression following `#` in a sized literal such as
    /// `0#8`, `1#w`, or `0#(w + 1)`. Only consumes a single atom or
    /// parenthesized expression so trailing postfix operations like
    /// `0#8.zextend(16)` or `0#8{3:0}` attach to the literal itself.
    fn parse_sized_literal_width(&mut self) -> Expr {
        if self.take_if_symbol(Symbol::LParen) {
            let start_span = self.prev_span();
            let inner = self.parse_expression();
            self.require_symbol(Symbol::RParen);
            return Expr::Paren {
                expr: Box::new(inner),
                span: self.span_from(start_span),
            };
        }
        let tok = self.advance();
        match tok.kind {
            TokenKind::Number(value) => Expr::Number {
                value,
                width: None,
                span: tok.span,
            },
            TokenKind::Ident(name) => Expr::Ident(Ident::new(name, tok.span)),
            TokenKind::Invalid(_) => Expr::Error(tok.span),
            _ => {
                self.unexpected_token(&tok, "width expression");
                Expr::Error(tok.span)
            }
        }
    }

    #[inline(never)]
    fn parse_case_expression(&mut self, start_span: Span) -> Expr {
        let scrutinee = self.parse_expression_opts(true, false, None);
        let mut arms = Vec::new();
        if self.require_symbol(Symbol::LBrace) {
            self.comma_separate_until(Symbol::RBrace, true, |p| {
                let pattern = match &p.current().kind {
                    TokenKind::Ident(s)
                        if s == "_"
                            && matches!(p.peek_kind(1), TokenKind::Symbol(Symbol::FatArrow)) =>
                    {
                        let ws = p.advance().span;
                        CasePattern::Wildcard(ws)
                    }
                    _ => CasePattern::Expr(p.parse_expression()),
                };
                p.require_symbol(Symbol::FatArrow);
                let body = p.parse_expression();
                let span = pattern.span().merge(body.span());
                arms.push(CaseArm {
                    pattern,
                    body,
                    span,
                });
            });
        }
        let span = start_span.merge(self.prev_span());
        Expr::Case {
            scrutinee: Box::new(scrutinee),
            arms,
            span,
        }
    }

    #[inline(never)]
    fn parse_match_expression(&mut self, start_span: Span) -> Expr {
        let scrutinee = self.parse_expression_opts(true, false, None);
        let mut arms = Vec::new();
        if self.require_symbol(Symbol::LBrace) {
            self.comma_separate_until(Symbol::RBrace, true, |p| {
                let variant = p.take_ident();
                let pattern = if let Some(v) = variant {
                    if v.name == "_" && !p.is_symbol(Symbol::LParen) {
                        Some(MatchPattern::Wildcard(v.span))
                    } else {
                        let binding = if p.take_if_symbol(Symbol::LParen) {
                            let b = p.take_ident();
                            p.require_symbol(Symbol::RParen);
                            b
                        } else {
                            None
                        };
                        let pspan = p.span_from(v.span);
                        Some(MatchPattern::Variant {
                            name: v,
                            binding,
                            span: pspan,
                        })
                    }
                } else {
                    None
                };
                p.require_symbol(Symbol::FatArrow);
                let body = p.parse_expression();
                if let Some(pattern) = pattern {
                    let span = pattern.span().merge(body.span());
                    arms.push(MatchArm {
                        pattern,
                        body,
                        span,
                    });
                }
            });
        }
        let span = start_span.merge(self.prev_span());
        Expr::Match {
            scrutinee: Box::new(scrutinee),
            arms,
            span,
        }
    }

    fn parse_field_access(&mut self, base: Option<Expr>, start_span: Span) -> Expr {
        if self.take_if_symbol(Symbol::LBrace) {
            let mut fields = Vec::new();
            self.comma_separate_until(Symbol::RBrace, true, |p| {
                let Some(name) = p.take_ident() else {
                    return;
                };
                let value = if p.take_if_symbol(Symbol::Colon) {
                    Some(p.parse_expression())
                } else {
                    None
                };
                let span = match &value {
                    Some(v) => name.span.merge(v.span()),
                    None => name.span,
                };
                fields.push(StructLitField { name, value, span });
            });
            Expr::StructLit {
                target: base.map(Box::new),
                fields,
                span: self.span_from(start_span),
            }
        } else if let Some((num, num_span)) = self.take_if_number() {
            match u32::try_from(num) {
                Ok(idx) => Expr::FieldAccess {
                    base: base.map(Box::new),
                    field: FieldName::Index(idx, num_span),
                    span: start_span.merge(num_span),
                },
                Err(_) => {
                    self.diagnostics.push(Diagnostic::error(
                        "invalid_number_literal",
                        num_span,
                        format!("Tuple field index `{num}` exceeds maximum supported index."),
                    ));
                    Expr::Error(start_span.merge(num_span))
                }
            }
        } else if let Some(ident) = self.take_if_ident() {
            if let Some(ref base_expr) = base
                && !matches!(base_expr, Expr::Error(_))
                && self.is_cursor_ident(&ident)
            {
                self.record_completion(CompletionContext::Dot {
                    receiver_end: base_expr.span().end,
                });
            }
            let span = start_span.merge(ident.span);
            Expr::FieldAccess {
                base: base.map(Box::new),
                field: FieldName::Named(ident),
                span,
            }
        } else {
            self.unexpected("field name or tuple index");
            Expr::Error(self.span_from(start_span))
        }
    }
}

/// Returns true when an `if` expression ends with a `{ ... }` block (including `else if` chains),
/// allowing an optional trailing semicolon in statement position.
fn is_block_ended_if(expr: &Expr) -> bool {
    match expr {
        Expr::If {
            then_branch,
            else_branch,
            ..
        } => match else_branch {
            Some(eb) => matches!(eb.as_ref(), Expr::Block(_)) || is_block_ended_if(eb),
            None => matches!(then_branch.as_ref(), Expr::Block(_)),
        },
        _ => false,
    }
}
