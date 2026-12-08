use std::{collections::BTreeMap, sync::Arc};

use cst::{
    Attribute, Constructor, Declaration, ExportEntry, ImportItem, Lambda, MemberAccess, Name, Parameter, Pattern,
};
use ids::{ExprId, NameId, PathId, PatternId, TopLevelId};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use crate::{
    diagnostics::{ConfusingBodyKind, Diagnostic, ErrorDefault, Hint, Location, Span},
    incremental,
    iterator_extensions::mapvec,
    lexer::{
        Lexer,
        token::{INDEX_ASSIGN_OPERATOR_FUNCTION_NAME, INDEX_OPERATOR_FUNCTION_NAME, Token},
    },
    name_resolution::namespace::SourceFileId,
    parser::{
        context::TopLevelContext,
        cst::{Argument, Extern, HandlePattern, Loop, LoopParameter, ParameterType, ReferenceKind},
    },
    shared_arc::Shared,
};

use self::cst::{
    Call, Cst, Definition, Expr, GenericParam, Import, KindAnnotation, Literal, Path, SequenceItem, TopLevelItem,
    TopLevelItemKind, Type, TypeDefinition, TypeDefinitionBody, TypeDefinitionKind, TypeKind,
};

pub mod context;
pub mod cst;
pub mod cst_printer;
pub mod desugar_context;
pub mod get_item;
pub mod ids;

#[derive(Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct ParseResult {
    pub cst: Cst,
    pub top_level_data: BTreeMap<TopLevelId, Shared<TopLevelContext>>,
}

type Result<T> = std::result::Result<T, ParseError>;

/// Diagnostics are only built when [Parser::report_errors] is set
struct ParseError(Option<Box<Diagnostic>>);

impl ParseError {
    fn with_hint(self, hint: Hint) -> Self {
        ParseError(self.0.map(|diagnostic| Box::new(diagnostic.with_hint(hint))))
    }
}

struct Parser<'tokens> {
    file_id: SourceFileId,
    tokens: &'tokens [(Token, Span)],
    diagnostics: Vec<Diagnostic>,
    top_level_data: BTreeMap<TopLevelId, Shared<TopLevelContext>>,

    /// Keep track of any name collisions in the top level items
    top_level_item_hashes: FxHashSet<u64>,

    current_context: TopLevelContext,

    token_index: usize,

    /// Each token's location, created on first use so nodes starting at the same token share it
    token_locations: Vec<std::cell::OnceCell<Location>>,

    /// When false, failures carry no diagnostic and recording one triggers a reparse with this set
    report_errors: bool,

    /// Failures recorded while `report_errors` was false
    unreported_errors: usize,

    /// Shared names for operators and compiler-inserted identifiers
    operator_names: FxHashMap<Token, Name>,
    static_names: FxHashMap<&'static str, Name>,
}

pub fn parse_impl(ctx: &incremental::Parse, db: &incremental::DbHandle) -> Arc<ParseResult> {
    incremental::enter_query();
    incremental::println(format_args!("Parsing {:?}", ctx.0));

    let file = ctx.0.get(db);
    let (tokens, errors) = Lexer::lex(&file.contents, ctx.0);
    for error in errors {
        db.accumulate(error);
    }

    let mut parser = Parser::new(ctx.0, &tokens, false);
    let mut result = parser.parse();
    if parser.unreported_errors != 0 {
        let token_locations = std::mem::take(&mut parser.token_locations);
        parser = Parser::new(ctx.0, &tokens, true);
        parser.token_locations = token_locations;
        result = parser.parse();
    }

    for diagnostic in parser.diagnostics {
        db.accumulate(diagnostic);
    }
    let result = Arc::new(result);

    incremental::exit_query();
    result
}

impl<'tokens> Parser<'tokens> {
    fn new(file_id: SourceFileId, tokens: &'tokens [(Token, Span)], report_errors: bool) -> Self {
        Self {
            file_id,
            tokens,
            diagnostics: Vec::new(),
            token_index: 0,
            token_locations: vec![std::cell::OnceCell::new(); tokens.len()],
            top_level_data: Default::default(),
            top_level_item_hashes: Default::default(),
            current_context: TopLevelContext::new(file_id),
            report_errors,
            unreported_errors: 0,
            operator_names: Default::default(),
            static_names: Default::default(),
        }
    }

    /// The name of an operator or builtin type token, e.g. `+` or `I32`
    fn operator_name(&mut self, token: &Token) -> Name {
        if let Some(name) = self.operator_names.get(token) {
            return name.clone();
        }
        let name = Arc::new(token.to_string());
        self.operator_names.insert(token.clone(), name.clone());
        name
    }

    fn static_name(&mut self, name: &'static str) -> Name {
        self.static_names.entry(name).or_insert_with(|| Arc::new(name.to_string())).clone()
    }

    fn parse(&mut self) -> ParseResult {
        let imports = self.parse_imports();
        let exports = self.parse_exports();
        let top_level_items = self.parse_top_level_items();
        self.accept(Token::Newline);
        let ending_comments = self.parse_comments();
        let cst = Cst { imports, exports, top_level_items, ending_comments };
        ParseResult { cst, top_level_data: std::mem::take(&mut self.top_level_data) }
    }

    /// Record a parse failure which was recovered from
    fn report(&mut self, error: ParseError) {
        match error.0 {
            Some(diagnostic) => self.diagnostics.push(*diagnostic),
            None => self.unreported_errors += 1,
        }
    }

    fn current_token(&self) -> &'tokens Token {
        &self.tokens[self.token_index.min(self.tokens.len() - 1)].0
    }

    fn peek_next_token(&self) -> &'tokens Token {
        &self.tokens[(self.token_index + 1).min(self.tokens.len() - 1)].0
    }

    fn try_peek_next_token(&self) -> Option<&'tokens Token> {
        self.tokens.get(self.token_index + 1).map(|(token, _span)| token)
    }

    /// True if positioned at an `(OP)` operator-reference form, i.e. the current token is `(`,
    /// the next is an overloadable operator, and the one after that is `)`. The trailing `)`
    /// check avoids treating `(not x)` (a parenthesized unary expression) as `(not) x`.
    fn at_operator_reference(&self) -> bool {
        *self.current_token() == Token::ParenthesisLeft
            && self.peek_next_token().is_overloadable_operator()
            && self.tokens.get(self.token_index + 2).map(|(t, _)| t) == Some(&Token::ParenthesisRight)
    }

    /// True if positioned at `(` identifier `:`
    fn at_parenthesized_name_colon(&self) -> bool {
        self.at_parenthesized_name_then(Token::Colon)
    }

    /// True if positioned at `(` identifier `token`
    fn at_parenthesized_name_then(&self, token: Token) -> bool {
        *self.current_token() == Token::ParenthesisLeft
            && matches!(self.peek_next_token(), Token::Identifier(_))
            && self.tokens.get(self.token_index + 2).map(|(t, _)| t) == Some(&token)
    }

    fn current_token_span(&self) -> Span {
        self.tokens[self.token_index].1
    }

    fn current_token_location(&self) -> Location {
        self.token_location(self.token_index)
    }

    fn token_location(&self, index: usize) -> Location {
        self.token_locations[index].get_or_init(|| self.tokens[index].1.in_file(self.file_id)).clone()
    }

    /// True if the current token is `|`, or a newline immediately followed by `|`.
    /// Used to detect the start of an or-pattern alternative or a handler/match branch.
    fn at_pipe(&self) -> bool {
        *self.current_token() == Token::Pipe
            || (*self.current_token() == Token::Newline && *self.peek_next_token() == Token::Pipe)
    }

    /// False if no `=` can occur before the current statement ends
    fn may_be_definition(&self) -> bool {
        for (index, (token, _)) in self.tokens.iter().enumerate().skip(self.token_index) {
            match token {
                Token::Equal | Token::Indent => return true,
                Token::Unindent | Token::EndOfInput => return false,
                // A function's signature may continue on the next line
                Token::Newline => match self.tokens.get(index + 1) {
                    Some((Token::Colon | Token::Can | Token::Is | Token::Equal, _)) => (),
                    _ => return false,
                },
                _ => (),
            }
        }
        false
    }

    /// False if the current line has no `with`, which a named constructor requires.
    fn may_be_named_constructor(&self) -> bool {
        for (token, _) in &self.tokens[self.token_index..] {
            match token {
                Token::With | Token::Indent => return true,
                Token::Newline | Token::Unindent | Token::EndOfInput => return false,
                _ => (),
            }
        }
        false
    }

    /// True if we are at (or past) the end of input
    fn at_end_of_input(&self) -> bool {
        // The +1 accounts for the last token being `Token::EndOfInput`
        self.token_index + 1 >= self.tokens.len()
    }

    /// Returns the previous token, if it exists.
    /// Returns the current token otherwise.
    fn previous_token(&self) -> &'tokens Token {
        &self.tokens[self.token_index.saturating_sub(1)].0
    }

    /// Returns the previous token's span, if it exists.
    /// Returns the current token's span otherwise.
    fn previous_token_span(&self) -> Span {
        self.tokens[self.token_index.saturating_sub(1)].1
    }

    /// Returns the previous token's location, if it exists.
    /// Returns the current token's location otherwise.
    fn previous_token_location(&self) -> Location {
        self.token_location(self.token_index.saturating_sub(1))
    }

    fn current_token_and_span(&self) -> &'tokens (Token, Span) {
        &self.tokens[self.token_index]
    }

    fn advance(&mut self) {
        self.token_index = (self.token_index + 1).min(self.tokens.len() - 1);
    }

    /// Advance the input if the current token matches the given token.
    /// Returns true if we advanced the input.
    fn accept(&mut self, token: Token) -> bool {
        if *self.current_token() == token {
            self.advance();
            true
        } else {
            false
        }
    }

    /// Advance the input if the current token matches the given token, or error otherwise.
    fn expect(&mut self, token: Token, message: &'static str) -> Result<()> {
        if self.accept(token) { Ok(()) } else { self.expected(message) }
    }

    /// Return a `ParserExpected` error.
    /// Uses the current token as the actual token for comparison and for the location for the error.
    fn expected<T>(&self, message: impl Into<String>) -> Result<T> {
        if !self.report_errors {
            return Err(ParseError(None));
        }
        let message = message.into();
        let actual = self.current_token().clone();
        let location = match self.current_token() {
            // If we were expecting something and got a newline, the error is on the previous line, not the current one.
            Token::Newline => self.previous_token_location(),
            _ => self.current_token_location(),
        };
        Err(ParseError(Some(Box::new(Diagnostic::ParserExpected { message, actual, location, hint: None }))))
    }

    /// Reserve a space for an expression.
    /// This can be more cache efficient to reserve the spaces for parent expressions
    /// before their children.
    fn reserve_expr(&mut self) -> ExprId {
        let id = self.current_context.exprs.push(Expr::Error);
        let id2 = self.current_context.expr_locations.push(self.current_token_location());
        assert_eq!(id, id2);
        id
    }

    fn insert_expr(&mut self, id: ExprId, expr: Expr, location: Location) {
        self.current_context.exprs[id] = expr;
        self.current_context.expr_locations[id] = location;
    }

    fn push_expr(&mut self, expr: Expr, location: Location) -> ExprId {
        let id = self.current_context.exprs.push(expr);
        let id2 = self.current_context.expr_locations.push(location);
        assert_eq!(id, id2);
        id
    }

    fn reserve_pattern(&mut self) -> PatternId {
        let id = self.current_context.patterns.push(Pattern::Error);
        let id2 = self.current_context.pattern_locations.push(self.current_token_location());
        assert_eq!(id, id2);
        id
    }

    fn insert_pattern(&mut self, id: PatternId, pattern: Pattern, location: Location) {
        self.current_context.patterns[id] = pattern;
        self.current_context.pattern_locations[id] = location;
    }

    fn push_pattern(&mut self, pattern: Pattern, location: Location) -> PatternId {
        let id = self.current_context.patterns.push(pattern);
        let id2 = self.current_context.pattern_locations.push(location);
        assert_eq!(id, id2);
        id
    }

    fn push_path(&mut self, path: Path, location: Location) -> PathId {
        let id = self.current_context.paths.push(path);
        let id2 = self.current_context.path_locations.push(location);
        assert_eq!(id, id2);
        id
    }

    fn push_name(&mut self, name: Name, location: Location) -> NameId {
        let id = self.current_context.names.push(name);
        let id2 = self.current_context.name_locations.push(location);
        assert_eq!(id, id2);
        id
    }

    /// Return a hash of the given data guaranteed to be unique within the current module.
    fn hash_top_level_data(top_level_item_hashes: &mut FxHashSet<u64>, data: &impl std::hash::Hash) -> u64 {
        for collisions in 0.. {
            let hash = ids::hash((data, collisions));
            if top_level_item_hashes.insert(hash) {
                return hash;
            }
        }
        unreachable!()
    }

    /// Create a new TopLevelId from the name of a given top level item.
    /// This is a specialized version to avoid cloning the string from the given NameId.
    fn new_top_level_id_from_name_id(&mut self, name: NameId) -> TopLevelId {
        let data = &self.current_context.names[name];
        let hash = Self::hash_top_level_data(&mut self.top_level_item_hashes, data);
        self.new_top_level_id_helper(hash)
    }

    /// Create a new TopLevelId from the name of a given top level item.
    fn new_top_level_id_from_pattern_id(&mut self, pattern: PatternId) -> TopLevelId {
        let hash = match &self.current_context.patterns[pattern] {
            Pattern::Variable(name) => {
                let data = &self.current_context.names[*name];
                Self::hash_top_level_data(&mut self.top_level_item_hashes, data)
            },
            // Default to a nonsense hash and rely on collision detection to deduplicate it
            _ => Self::hash_top_level_data(&mut self.top_level_item_hashes, &()),
        };

        self.new_top_level_id_helper(hash)
    }

    fn new_top_level_id_helper(&mut self, hash: u64) -> TopLevelId {
        let id = TopLevelId::new(self.file_id, hash);
        let empty_context = TopLevelContext::new(self.file_id);
        let old_context = std::mem::replace(&mut self.current_context, empty_context);
        self.top_level_data.insert(id, Shared::new(old_context));
        id
    }

    /// Return the location of an ExprId within the current context
    fn expr_location(&self, expr: ExprId) -> Location {
        self.current_context.expr_locations[expr].clone()
    }

    /// Skip all tokens up to the next newline (or unindent) token.
    /// If an Indent token is encountered we'll try to match indents and unindents
    /// so that any newlines in between are skipped.
    fn recover_to_next_newline_or_unindent(&mut self) {
        let mut indents = 0;

        loop {
            match self.current_token() {
                Token::Newline => {
                    if indents == 0 {
                        break;
                    }
                },
                Token::Indent => indents += 1,
                Token::Unindent => {
                    // Since we could recover from anywhere in the program, its possible
                    // we recover from, e.g. the middle of a function body and hit an
                    // unindent before we hit a newline.
                    if indents == 0 {
                        break;
                    } else {
                        indents -= 1;
                    }
                },
                Token::EndOfInput => return,
                _ => (),
            }
            self.advance();
        }

        while !self.at_end_of_input() && *self.current_token() != Token::Newline {
            self.advance();
        }
    }

    /// Try to recover to the target token (not consuming it), stopping
    /// early if any of the `too_far` tokens (or EOF) are found.
    /// Returns `true` if we successfully recovered, or `false` if any
    /// of the `too_far` tokens were encountered first.
    fn recover_to(&mut self, target: Token, too_far: &[Token]) -> bool {
        loop {
            let token = self.current_token();

            if *token == target {
                break true;
            } else if *token == Token::EndOfInput || too_far.contains(token) {
                break false;
            } else {
                self.advance();
            }
        }
    }

    /// Try to parse an item using the given parser. On failure,
    /// report the error and recover by skipping all tokens up to
    /// next newline or unindent token.
    ///
    /// Note that this will also attempt to match indents to unindents.
    /// So any newlines within indented blocks will be skipped until an
    /// unbalanced unindent or newline on the same indentation level is found.
    fn try_parse_or_recover_to_newline<T>(&mut self, parser: impl FnOnce(&mut Self) -> Result<T>) -> Option<T> {
        match parser(self) {
            Ok(item) => Some(item),
            Err(error) => {
                self.report(error);
                self.recover_to_next_newline_or_unindent();
                None
            },
        }
    }

    /// Run the given parse function and return its result on success.
    ///
    /// On error, try to recover to the given token, stopping short if any of
    /// the `too_far` tokens (or EOF) are found first. On a successful recovery,
    /// return the given default error value. Otherwise return the original error.
    fn parse_with_recovery<T>(
        &mut self, f: impl FnOnce(&mut Self) -> Result<T>, recover_to: Token, too_far: &[Token],
    ) -> Result<T>
    where
        T: ErrorDefault,
    {
        match f(self) {
            Ok(typ) => Ok(typ),
            Err(error) => {
                let location = self.current_token_location();
                if self.recover_to(recover_to, too_far) {
                    self.report(error);
                    Ok(T::error_default(location))
                } else {
                    Err(error)
                }
            },
        }
    }

    /// Same as `parse_with_expr` but recovers with `Expr::Error` with an approximated location
    /// since `ExprId` does not implement `ErrorDefault`.
    fn parse_expr_with_recovery(
        &mut self, f: impl FnOnce(&mut Self) -> Result<ExprId>, recover_to: Token, too_far: &[Token],
    ) -> Result<ExprId> {
        match f(self) {
            Ok(typ) => Ok(typ),
            Err(error) => {
                let start = self.current_token_span();
                if self.recover_to(recover_to, too_far) {
                    self.report(error);
                    let end = self.current_token_span();
                    let location = start.to(&end).in_file(self.file_id);
                    let expr = self.push_expr(Expr::Error, location);
                    Ok(expr)
                } else {
                    Err(error)
                }
            },
        }
    }

    fn parse_imports(&mut self) -> Vec<Import> {
        let mut imports = Vec::new();
        self.accept(Token::Newline);

        loop {
            let position_before_comments = self.token_index;
            let comments = self.parse_comments();

            if !self.accept(Token::Import) {
                // The comments, if any, should be attached to the next top level item
                // since there is no import here.
                self.token_index = position_before_comments;
                break;
            }

            let start = self.current_token_span();
            if let Some((mut path, first_item)) = self.try_parse_or_recover_to_newline(Self::parse_import_path) {
                // `import Foo`: there is a single item and no crate to import it from
                if path.components.is_empty() {
                    let location = first_item.1;
                    self.diagnostics.push(Diagnostic::ExpectedPathForImport { location });
                    self.recover_to_next_newline_or_unindent();
                    continue;
                }

                let crate_name = String::clone(&path.components.remove(0).0);
                let mut items = vec![first_item];

                if self.accept(Token::Comma) {
                    items.extend(self.delimited_until_recover(
                        Token::Comma,
                        &[Token::Newline, Token::EndOfInput, Token::Unindent],
                        Self::parse_import_item,
                    ));
                }

                let end = self.previous_token_span();
                let location = start.to(&end).in_file(self.file_id);
                let path = path.into_file_path();
                imports.push(Import { comments, crate_name, module_path: path, items, location });
            }

            self.expect_newline_with_recovery("a newline after the import");
        }

        imports
    }

    fn parse_exports(&mut self) -> Option<Vec<ExportEntry>> {
        use Token::{Comma, EndOfInput, Export, Newline};
        self.accept(Newline);

        let position_before_comments = self.token_index;
        let _comments = self.parse_comments();

        if !self.accept(Export) {
            self.token_index = position_before_comments;
            return None;
        }

        let items = self.delimited_until_recover(Comma, &[Newline, EndOfInput], |this| {
            let (name, location) = this
                .parse_ident_or_type_name()
                .map_err(|_| this.expected::<()>("an identifier, type name, or operator to export").unwrap_err())?;

            // `Type.method` or `Type.Variant`
            if this.accept(Token::MemberAccess) {
                let (method, method_location) = this
                    .parse_ident_or_type_name()
                    .map_err(|_| this.expected::<()>("a method name to export").unwrap_err())?;
                Ok(ExportEntry { qualifier: Some((name, location)), name: method, location: method_location })
            } else {
                Ok(ExportEntry { qualifier: None, name, location })
            }
        });

        if *self.current_token() != Newline {
            let error = self.expected::<()>("an identifier, type name, or operator to export").unwrap_err();
            self.report(error);
            self.recover_to_next_newline_or_unindent();
        }

        self.accept(Newline);
        Some(items)
    }

    fn expect_newline_with_recovery(&mut self, error_message: &'static str) {
        let expect_newline = |this: &mut Self| this.expect(Token::Newline, error_message);
        if self.try_parse_or_recover_to_newline(expect_newline).is_none() {
            // We should have recovered to a newline by this point, so we need to parse it again.
            // Don't error here, the only errors possible are if we recover to an Unindent or
            // the end of
            // the file.
            expect_newline(self).ok();
        }
    }

    // type_path: (typename '.')* typename
    fn parse_type_path(&mut self) -> Result<Path> {
        let location = self.current_token_location();
        let mut components = vec![(self.parse_type_name()?, location)];

        while self.accept(Token::MemberAccess) {
            let location = self.current_token_location();
            components.push((self.parse_type_name()?, location));
        }

        Ok(Path { components })
    }

    /// type_or_impl_path: (typename '.')* (typename | ident)
    fn parse_type_or_impl_path(&mut self) -> Result<Path> {
        let location = self.current_token_location();
        let mut components = vec![(self.parse_type_name()?, location)];

        while self.accept(Token::MemberAccess) {
            let location = self.current_token_location();
            let is_impl = matches!(self.current_token(), Token::Identifier(_));
            let name = if is_impl { self.parse_ident()? } else { self.parse_type_name()? };
            components.push((name, location));
            if is_impl {
                break;
            }
        }

        Ok(Path { components })
    }

    /// import_path: (typename '.')* import_item
    ///
    /// Returns the crate & module path along with the first item imported from it.
    fn parse_import_path(&mut self) -> Result<(Path, (ImportItem, Location))> {
        let mut components = Vec::new();

        while matches!(self.current_token(), Token::TypeName(_)) && *self.peek_next_token() == Token::MemberAccess {
            let typename = self.parse_type_name()?;
            components.push((typename, self.previous_token_location()));
            self.advance();
        }

        Ok((Path { components }, self.parse_import_item()?))
    }

    /// import_item: ident | typename | 'type' | 'module' | 'impl'
    fn parse_import_item(&mut self) -> Result<(ImportItem, Location)> {
        let item = match self.current_token() {
            Token::Type => ImportItem::Type,
            Token::Module => ImportItem::Module,
            Token::Impl => ImportItem::Impl,
            _ => {
                return match self.parse_ident_or_type_name() {
                    Ok((name, location)) => Ok((ImportItem::Name(name), location)),
                    Err(_) => self.expected("an identifier, type name, `type`, `module`, or `impl`"),
                };
            },
        };
        let location = self.current_token_location();
        self.advance();
        Ok((item, location))
    }

    /// value_path: (typename '.')* (ident | typename)
    fn parse_value_path(&mut self) -> Result<Path> {
        let mut components = Vec::new();

        while matches!(self.current_token(), Token::TypeName(_)) || self.at_operator_reference() {
            let typename = self.parse_type_name()?;
            let location = self.previous_token_location();
            components.push((typename, location));

            if !self.accept(Token::MemberAccess) {
                return Ok(Path { components });
            }
        }

        // If we made it here we had a trailing `.` but the token after it was not a typename,
        // so it must be a variable name.
        let location = self.current_token_location();
        components.push((self.parse_ident()?, location));
        Ok(Path { components })
    }

    fn parse_top_level_items(&mut self) -> Vec<Shared<TopLevelItem>> {
        let mut items = Vec::new();

        while !self.at_end_of_input() {
            let start_index = self.token_index;

            let position_before_comments = self.token_index;
            let comments = self.parse_comments();

            // We may have comments at the end of the file not attached to any top level item
            if self.at_end_of_input() {
                self.token_index = position_before_comments;
                return items;
            }

            if let Some(item) = self.try_parse_or_recover_to_newline(|this| this.parse_top_level_item(comments)) {
                items.push(Shared::new(item));
            }

            // In case there is no newline at the end of the file
            if self.at_end_of_input() {
                break;
            }
            self.expect_newline_with_recovery("a newline after the top level item");

            // Advance to prevent infinite loops if no progress was made
            // This is usually indicative of a parser bug elsewhere
            if self.token_index == start_index {
                self.advance();
            }
        }

        items
    }

    fn parse_top_level_item(&mut self, comments: Vec<String>) -> Result<TopLevelItem> {
        let attributes = self.parse_attributes()?;
        let id: TopLevelId;

        let kind = match self.current_token() {
            Token::Identifier(_) | Token::TypeName(_) | Token::ParenthesisLeft | Token::Implicit => {
                let definition = self.parse_definition()?;
                // parse_definition can eat the trailing newline
                if *self.previous_token() == Token::Newline {
                    self.token_index -= 1;
                }

                id = self.new_top_level_id_from_pattern_id(definition.pattern);
                TopLevelItemKind::Definition(definition)
            },
            Token::Shared | Token::Type => {
                let definition = self.parse_type_definition()?;
                id = self.new_top_level_id_from_name_id(definition.name);
                TopLevelItemKind::TypeDefinition(definition)
            },
            Token::Trait => {
                let trait_definition = self.parse_trait_definition()?;
                id = self.new_top_level_id_from_name_id(trait_definition.name);
                TopLevelItemKind::TraitDefinition(trait_definition)
            },
            Token::Effect => {
                let (name, item) = self.parse_effect_definition()?;
                id = self.new_top_level_id_from_name_id(name);
                item
            },
            Token::Impl => {
                let trait_impl = self.parse_trait_impl()?;
                id = self.new_top_level_id_from_name_id(trait_impl.name);
                TopLevelItemKind::TraitImpl(trait_impl)
            },
            _ => return self.expected("a top-level item"),
        };

        Ok(TopLevelItem { id, attributes, comments, kind })
    }

    fn parse_comments(&mut self) -> Vec<String> {
        let mut comments = Vec::new();

        while let Token::DocComment(comment) = self.current_token() {
            comments.push(comment.clone());
            self.advance();
            self.accept(Token::Newline);
        }

        comments
    }

    /// attribute: '#' ident atom*
    /// Terminated by a newline or another '#'
    fn parse_attribute(&mut self) -> Result<Attribute> {
        let start_location = self.current_token_location();
        self.advance(); // `#`
        let name = self.parse_ident()?;

        let mut args = Vec::new();
        while !matches!(self.current_token(), Token::Newline | Token::Octothorpe) && !self.at_end_of_input() {
            args.push(self.parse_atom(0, false)?);
        }

        let location = start_location.to(&self.previous_token_location());
        Ok(Attribute { name, args, location })
    }

    /// attributes: (attribute newline?)*
    fn parse_attributes(&mut self) -> Result<Vec<Attribute>> {
        let mut attributes = Vec::new();

        while *self.current_token() == Token::Octothorpe {
            let attr = self.try_parse_or_recover_to_newline(Self::parse_attribute);
            attributes.extend(attr);
            self.accept(Token::Newline);
        }

        Ok(attributes)
    }

    /// definition: non_function_definition | function_definition
    fn parse_definition(&mut self) -> Result<Definition> {
        match self.current_token() {
            Token::Var => self.parse_non_function_definition(),
            Token::TypeName(_) if self.at_method_definition() => {
                self.advance();
                self.expected("a parameter or `=`").map_err(|error| error.with_hint(Hint::NoMethods))
            },
            _ => {
                if let Ok(function) = self.try_(Self::parse_function_definition) {
                    Ok(function)
                } else {
                    self.parse_non_function_definition()
                }
            },
        }
    }

    /// Is this the start of a definition in the removed method syntax, `Type.name ...`?
    fn at_method_definition(&self) -> bool {
        *self.peek_next_token() == Token::MemberAccess
            && matches!(self.tokens.get(self.token_index + 2), Some((Token::Identifier(_), _)))
    }

    /// non_function_definition: 'implicit'? 'mut'? pattern '=' expression
    fn parse_non_function_definition(&mut self) -> Result<Definition> {
        let implicit = self.accept(Token::Implicit);
        let mutable = self.accept(Token::Var);
        let pattern = self.parse_pattern()?;
        self.expect(Token::Equal, "`=` to begin the function body")?;

        let rhs = self
            .try_parse_or_recover_to_newline(|this| this.parse_block_or_expression())
            .unwrap_or_else(|| self.push_expr(Expr::Error, self.current_token_location()));

        Ok(Definition::new(implicit, mutable, pattern, rhs))
    }

    /// function_definition: function_name_pattern parameter+ (':' typ)? effects_clause '=' expression
    fn parse_function_definition(&mut self) -> Result<Definition> {
        let start_location = self.current_token_location();
        let implicit = self.accept(Token::Implicit);
        let name = self.parse_function_name_pattern()?;
        let parameters = self.parse_function_parameters()?;
        let (return_type, effects) = self.parse_function_signature_tail()?;

        let lambda_id = self.reserve_expr();
        let body = self
            .try_parse_or_recover_to_newline(|this| this.parse_block_or_expression())
            .unwrap_or_else(|| self.push_expr(Expr::Error, self.current_token_location()));

        let lambda = Expr::Lambda(Lambda { return_type, effects, ..Lambda::new(parameters, body) });
        self.insert_expr(lambda_id, lambda, start_location);
        Ok(Definition::new(implicit, false, name, lambda_id))
    }

    /// function_signature_tail: (':' typ)? effects_clause '='
    fn parse_function_signature_tail(&mut self) -> Result<(Option<Type>, Option<Vec<Type>>)> {
        self.accept(Token::Newline);

        let return_type = self.accept(Token::Colon).then_some(()).and_then(|_| {
            self.parse_with_recovery(Self::parse_pair_type, Token::Equal, &[Token::Newline, Token::Indent]).ok()
        });

        let effects = self.parse_effects_clause()?;
        self.expect(Token::Equal, "`=` to begin the function body")?;
        Ok((return_type, effects))
    }

    fn parse_function_name_pattern(&mut self) -> Result<PatternId> {
        self.with_pattern_id_and_location(|this| match this.current_token() {
            Token::Identifier(_) | Token::ParenthesisLeft => this.parse_ident_id().map(Pattern::Variable),
            Token::TypeName(_) => this.parse_type_name_id().map(Pattern::Variable),
            _ => this.expected("a definition name"),
        })
    }

    fn parse_type_definition(&mut self) -> Result<TypeDefinition> {
        let shared = self.accept(Token::Shared);
        let mutable = shared && self.accept(Token::Mut);

        self.expect(Token::Type, "`type`")?;
        let name = self.parse_type_name_id()?;
        let generics = self.parse_generics(true);
        self.expect(Token::Equal, "`=` to begin the type definition").map_err(|e| match self.current_token() {
            Token::Newline | Token::EndOfInput => e.with_hint(Hint::FieldlessTypesNeedConstructors),
            _ => e,
        })?;

        let body = self.parse_type_body()?;

        Ok(TypeDefinition { shared, mutable, name, generics, body, kind: TypeDefinitionKind::Type })
    }

    /// generics: ( ident | '(' ident (':' kind)? ('=' type)? ')' )*
    fn parse_generics(&mut self, allow_defaults: bool) -> Vec<GenericParam> {
        self.many0(|this| this.parse_generic_param(allow_defaults))
    }

    /// generic_param: '(' ident (':' kind)? ('=' type)? ')'
    ///              | ident
    fn parse_generic_param(&mut self, allow_defaults: bool) -> Result<GenericParam> {
        match self.current_token() {
            Token::Identifier(_) => {
                let name = self.parse_ident_id()?;
                Ok(GenericParam { name, kind: None, default: None })
            },
            Token::Apostrophe if matches!(self.try_peek_next_token(), Some(Token::Identifier(_))) => {
                self.advance();
                let name = self.parse_ident_id()?;
                Ok(GenericParam { name, kind: Some(KindAnnotation::Place), default: None })
            },
            Token::ParenthesisLeft
                if self.at_parenthesized_name_colon()
                    || (allow_defaults && self.at_parenthesized_name_then(Token::Equal)) =>
            {
                self.advance();
                let name = self.parse_ident_id()?;
                let kind = if self.accept(Token::Colon) { Some(self.parse_kind_annotation()?) } else { None };
                let default = if allow_defaults && self.accept(Token::Equal) { Some(self.parse_type()?) } else { None };
                self.expect(Token::ParenthesisRight, "a closing `)` after the generic parameter")?;
                Ok(GenericParam { name, kind, default })
            },
            _ => self.expected("a generic parameter"),
        }
    }

    /// kind: 'type' | 'U32' | 'effect'
    /// TODO: type constructor kinds
    fn parse_kind_annotation(&mut self) -> Result<KindAnnotation> {
        match self.current_token() {
            Token::Type => {
                self.advance();
                Ok(KindAnnotation::Type)
            },
            Token::IntegerType(crate::lexer::token::IntegerKind::U32) => {
                self.advance();
                Ok(KindAnnotation::U32)
            },
            Token::Effect => {
                self.advance();
                Ok(KindAnnotation::Effect)
            },
            _ => self.expected("a kind annotation (`type`, `U32`, or `effect`)"),
        }
    }

    fn parse_type_body(&mut self) -> Result<TypeDefinitionBody> {
        match self.current_token() {
            Token::Indent => self.parse_indented(Self::parse_indented_type_body),
            _ => self.parse_non_indented_type_body(),
        }
    }

    fn parse_indented_type_body(&mut self) -> Result<TypeDefinitionBody> {
        match self.current_token() {
            Token::Identifier(_) if *self.peek_next_token() == Token::Colon => {
                let fields = self.delimited(
                    |this| {
                        let field_name = this.parse_ident_id()?;
                        this.expect(Token::Colon, "a colon separating the field name from its type")?;
                        let field_type = this.parse_type()?;
                        this.accept(Token::Comma);
                        Ok((field_name, field_type))
                    },
                    Token::Newline,
                    false,
                );
                Ok(TypeDefinitionBody::Struct(fields))
            },
            // enum
            Token::Pipe => {
                let mut variants = self.delimited(
                    |this| {
                        this.expect(Token::Pipe, "`|`")?;
                        let variant_name = this.parse_type_name_id()?;
                        let parameters = this.parse_variant_fields();
                        Ok((variant_name, parameters))
                    },
                    Token::Newline,
                    // Trailing here so a following `with` clause doesn't give a "expected `|`" error
                    true,
                );
                let common_fields = self.parse_with_clause_fields();
                Self::append_common_fields(&mut variants, &common_fields);
                Ok(TypeDefinitionBody::Enum(variants, common_fields))
            },
            _ => match self.parse_type() {
                Ok(typ) => Ok(TypeDefinitionBody::Alias(typ)),
                Err(_) => self.expected("a field name or `|` to start this type body"),
            },
        }
    }

    fn parse_non_indented_type_body(&mut self) -> Result<TypeDefinitionBody> {
        match self.current_token() {
            // struct
            Token::Identifier(_) if *self.peek_next_token() == Token::Colon => {
                let fields = self.delimited(
                    |this| {
                        let field_name = this.parse_ident_id()?;
                        this.expect(Token::Colon, "a colon separating the field name from its type")?;
                        // Can't allow a pair type if we're using `,` as a field separator
                        let field_type = this.parse_type_no_pair()?;
                        Ok((field_name, field_type))
                    },
                    Token::Comma,
                    true,
                );
                Ok(TypeDefinitionBody::Struct(fields))
            },
            // enum
            Token::Pipe => {
                let mut variants = self.many0(|this| {
                    this.expect(Token::Pipe, "`|`")?;
                    let variant_name = this.parse_type_name_id()?;
                    let parameters = this.parse_variant_fields();
                    Ok((variant_name, parameters))
                });
                let common_fields = self.parse_with_clause_fields();
                Self::append_common_fields(&mut variants, &common_fields);
                Ok(TypeDefinitionBody::Enum(variants, common_fields))
            },
            _ => match self.parse_type() {
                Ok(typ) => Ok(TypeDefinitionBody::Alias(typ)),
                Err(_) => self.expected("a field name or `|` to start this type body"),
            },
        }
    }

    /// with_clause: 'with' ident ':' type (',' ident ':' type)*
    fn parse_with_clause_fields(&mut self) -> Vec<(NameId, Type)> {
        if !self.accept(Token::With) {
            return Vec::new();
        }

        self.delimited(
            |this| {
                let field_name = this.parse_ident_id()?;
                this.expect(Token::Colon, "a colon separating the shared field name from its type")?;
                let field_type = this.parse_type_no_pair()?;
                Ok((field_name, field_type))
            },
            Token::Comma,
            true,
        )
    }

    /// Append each of `common_fields` to every variant of `variants`
    fn append_common_fields(variants: &mut [(NameId, Vec<(Option<NameId>, Type)>)], common_fields: &[(NameId, Type)]) {
        for (_, fields) in variants.iter_mut() {
            fields.extend(common_fields.iter().map(|(field_name, typ)| (Some(*field_name), typ.clone())));
        }
    }

    /// variant_fields: (named_field | type_arg)*
    fn parse_variant_fields(&mut self) -> Vec<(Option<NameId>, Type)> {
        self.many0(|this| {
            if this.at_parenthesized_name_colon() {
                this.expect(Token::ParenthesisLeft, "a `(` to start the named field")?;
                let field_name = this.parse_ident_id()?;
                this.expect(Token::Colon, "a colon separating the field name from its type")?;
                let field_type = this.parse_type()?;
                this.expect(Token::ParenthesisRight, "a `)` to close the named field")?;
                Ok((Some(field_name), field_type))
            } else {
                let typ = this.parse_type_arg()?;
                Ok((None, typ))
            }
        })
    }

    /// Parse an indented block using the given failable parser.
    /// On failure recovers to the unindent token and returns T::error_default.
    /// This only fails if there was no indent to begin with.
    fn parse_indented<T>(&mut self, parser: impl FnOnce(&mut Self) -> Result<T>) -> Result<T>
    where
        T: ErrorDefault,
    {
        self.expect(Token::Indent, "an indent")?;
        // A newline is rarely possible here if a doc-comment is the first item after an indent
        self.accept(Token::Newline);

        let result = parser(self);

        let expect_unindent = if result.is_err() {
            // If this returns false we reached the end of input without finding an unindent
            self.recover_to(Token::Unindent, &[])
        } else {
            true
        };

        if expect_unindent && let Err(error) = self.expect(Token::Unindent, "the end of this block") {
            // If we stopped short of the unindent, skip everything until the unindent
            self.report(error);
            if self.recover_to(Token::Unindent, &[]) {
                self.advance();
            }
        }

        Ok(result.unwrap_or_else(|_| T::error_default(self.current_token_location())))
    }

    /// type: pair_type ('can' effect_list)?
    ///
    /// `a can e` is short for `once fn Unit => a can e`
    fn parse_type(&mut self) -> Result<Type> {
        let typ = self.parse_pair_type()?;

        if !self.accept(Token::Can) {
            return Ok(typ);
        }

        let effects = Some(self.parse_effect_list());
        let location = typ.location.to(&self.previous_token_location());
        let parameters = vec![ParameterType::explicit(Type::new(TypeKind::Unit, typ.location.clone()))];
        let environment = Some(Box::new(Type::new(TypeKind::RigidHole, typ.location.clone())));
        let return_type = Box::new(typ);
        let function = cst::FunctionType { once: true, parameters, environment, return_type, effects };
        Ok(Type::new(TypeKind::Function(function), location))
    }

    fn parse_reference_type(&mut self) -> Result<Type> {
        let start = self.current_token_location();
        let kind = match self.current_token() {
            Token::Ref => cst::ReferenceKind::Ref,
            Token::Mut => cst::ReferenceKind::Mut,
            Token::Imm => cst::ReferenceKind::Imm,
            _ => return self.expected("a reference type"),
        };

        self.advance();
        let unstable = self.accept(Token::ExclamationMark);
        self.parse_reference_element_type(kind, start, unstable)
    }

    fn parse_reference_element_type(
        &mut self, kind: cst::ReferenceKind, ref_location: Location, unstable: bool,
    ) -> Result<Type> {
        // `(mut 'p)` may also start an element type like `(mut 'p t)`
        let place_mode =
            if self.at_place_mode() && !unstable { self.try_(Self::parse_place_or_place_mode).ok() } else { None };

        let explicit_place = place_mode.is_some() || matches!(self.current_token(), Token::Apostrophe);
        let place = if let Some(place) = place_mode {
            place
        } else if explicit_place {
            if unstable {
                return self.expected("a type, since `!` after a reference keyword elides the place");
            }
            self.parse_place_type()?
        } else {
            Type::new(TypeKind::ImplicitPlace { unstable }, ref_location.clone())
        };

        match self.parse_type_application() {
            Ok(application) => {
                let location = ref_location.to(&application.location);
                let ref_type = Type::new(TypeKind::Reference(kind), ref_location);
                Ok(Type::new(TypeKind::Application(Box::new(ref_type), vec![place, application]), location))
            },
            // `mut 'a` with no element is a place, as in `Slice (mut 'a) t`
            Err(_) if explicit_place => {
                let location = ref_location.to(&place.location);
                Ok(Type::new(TypeKind::PlaceMode(kind, Box::new(place)), location))
            },
            Err(_) => Ok(Type::new(TypeKind::Reference(kind), ref_location)),
        }
    }

    /// Are we at a parenthesized place like `(mut 'a)`?
    fn at_place_mode(&self) -> bool {
        matches!(self.current_token(), Token::ParenthesisLeft)
            && matches!(self.try_peek_next_token(), Some(Token::Ref | Token::Mut | Token::Imm))
            && self.tokens.get(self.token_index + 2).map(|(token, _)| token) == Some(&Token::Apostrophe)
    }

    /// place_or_place_mode: place_type | '(' ('ref' | 'mut' | 'imm') place_type ')'
    fn parse_place_or_place_mode(&mut self) -> Result<Type> {
        if !self.at_place_mode() {
            return self.parse_place_type();
        }
        let start = self.current_token_location();
        self.advance();
        let kind = cst::ReferenceKind::from_token(self.current_token());
        self.advance();
        let place = self.parse_place_or_place_mode()?;
        self.expect(Token::ParenthesisRight, "a `)` to close the place")?;
        let location = start.to(&self.previous_token_location());
        Ok(Type::new(TypeKind::PlaceMode(kind, Box::new(place)), location))
    }

    /// place_type: "'" place_path
    ///           | "'(" place_path (',' place_path)* ')'
    fn parse_place_type(&mut self) -> Result<Type> {
        let start = self.current_token_location();
        self.expect(Token::Apostrophe, "a `'` to start a place")?;

        let paths = if self.accept(Token::ParenthesisLeft) {
            let paths = self.delimited_until(Token::Comma, Token::ParenthesisRight, Self::parse_place_path)?;
            self.expect(Token::ParenthesisRight, "a `)` to close the list of places")?;
            if paths.is_empty() {
                return self.expected("at least one place");
            }
            paths
        } else {
            vec![self.parse_place_path()?]
        };

        let location = start.to(&self.previous_token_location());
        Ok(Type::new(TypeKind::Place(paths), location))
    }

    /// place_path: ident ('.' member_name | '!')*
    fn parse_place_path(&mut self) -> Result<cst::PlacePath> {
        let root = self.parse_ident_id()?;
        let mut segments = Vec::new();
        loop {
            if self.accept(Token::ExclamationMark) {
                segments.push(cst::PlaceSegment::Unstable);
            } else if matches!(self.current_token(), Token::MemberAccess)
                && matches!(self.try_peek_next_token(), Some(Token::Identifier(_) | Token::IntegerLiteral(..)))
            {
                self.advance();
                segments.push(cst::PlaceSegment::Field(self.parse_member_name()?));
            } else {
                return Ok(cst::PlacePath { root, segments });
            }
        }
    }

    fn parse_function_type(&mut self) -> Result<Type> {
        let start = self.current_token_location();

        let once = self.accept(Token::Once);
        self.expect(Token::Fn, "`fn` to start this function type")?;

        let mut parameters = self.many0(Self::parse_parameter_type);
        if parameters.is_empty() {
            parameters.push(ParameterType::explicit(Type::new(TypeKind::Unit, start.clone())));
        }

        let mut environment = if self.accept(Token::BracketLeft) {
            let typ = self.parse_type()?;
            self.expect(Token::BracketRight, "`]` to terminate the closure's `[` from the environment parameter")?;
            Some(Box::new(typ))
        } else {
            None
        };

        if environment.is_none() && self.accept(Token::FatArrow) {
            let location = self.previous_token_location();
            environment = Some(Box::new(Type::new(TypeKind::RigidHole, location)));
        } else {
            self.expect(Token::RightArrow, "`->` to separate this function type's parameters from its return type")?;
        }

        let return_type = Box::new(self.parse_pair_type()?);
        let effects = self.parse_effects_clause()?;
        let location = start.to(&self.previous_token_location());

        let function = cst::FunctionType { once, parameters, environment, return_type, effects };
        Ok(Type::new(TypeKind::Function(function), location))
    }

    /// effects_clause: 'is' 'pure' | 'can' effect_list
    fn parse_effects_clause(&mut self) -> Result<Option<Vec<Type>>> {
        if self.accept(Token::Is) {
            self.expect(Token::Pure, "`pure` after `is`")?;
            Ok(Some(Vec::new()))
        } else if self.accept(Token::Can) {
            Ok(Some(self.parse_effect_list()))
        } else {
            Ok(None)
        }
    }

    /// effect_list: type_application (',' type_application)*
    fn parse_effect_list(&mut self) -> Vec<Type> {
        self.delimited(Self::parse_type_application, Token::Comma, false)
    }

    /// pair_type: type_no_pair ',' pair_type
    ///          | type_no_pair
    fn parse_pair_type(&mut self) -> Result<Type> {
        let typ = self.parse_type_no_pair()?;

        // Fast path: this is not a pair type
        if *self.current_token() != Token::Comma {
            return Ok(typ);
        }

        let mut types = vec![typ];
        let mut commas = Vec::with_capacity(1);

        while *self.current_token() == Token::Comma {
            commas.push(self.parse_comma_as_path()?);
            types.push(self.parse_type_no_pair()?);
        }

        // `,` is right-associative
        let mut typ = types.pop().expect("Should always have at least one type");
        assert_eq!(commas.len(), types.len());

        while let (Some(comma), Some(lhs)) = (commas.pop(), types.pop()) {
            let location = lhs.location.to(&typ.location);
            let pair_location = self.current_context.path_locations[comma].clone();
            let pair = Type::new(TypeKind::Named(comma), pair_location);
            typ = Type::new(TypeKind::Application(Box::new(pair), vec![lhs, typ]), location);
        }

        Ok(typ)
    }

    fn parse_type_no_pair(&mut self) -> Result<Type> {
        match self.current_token() {
            Token::Fn | Token::Once => self.parse_function_type(),
            Token::Ref | Token::Mut | Token::Imm => self.parse_reference_type(),
            Token::Forall => self.parse_forall_type(),
            _ => self.parse_effect_union_type(),
        }
    }

    /// effect_union_type: type_application ('&' type_application)*
    fn parse_effect_union_type(&mut self) -> Result<Type> {
        let start = self.current_token_location();
        let typ = self.parse_type_application()?;

        if *self.current_token() != Token::Ampersand {
            return Ok(typ);
        }

        let mut operands = vec![typ];
        while self.accept(Token::Ampersand) {
            operands.push(self.parse_type_application()?);
        }

        let location = start.to(&self.previous_token_location());
        Ok(Type::new(TypeKind::EffectUnion(operands), location))
    }

    /// forall_type: 'forall' generic_param+ '.' type
    fn parse_forall_type(&mut self) -> Result<Type> {
        let start = self.current_token_location();
        self.expect(Token::Forall, "`forall` to start this polytype")?;

        let generics = self.parse_generics(false);
        if generics.is_empty() {
            return self.expected("a generic parameter after `forall`");
        }
        self.expect(Token::MemberAccess, "a `.` to separate the generics from the body of the `forall`")?;

        let body = Box::new(self.parse_type()?);
        let location = start.to(&self.previous_token_location());
        Ok(Type::new(TypeKind::Forall(generics, body), location))
    }

    /// Parses a type application or a single type argument
    /// type_application: parse_type_arg+
    fn parse_type_application(&mut self) -> Result<Type> {
        let typ = self.parse_type_arg()?;
        let args = self.many0(Self::parse_type_arg);

        if args.is_empty() {
            Ok(typ)
        } else {
            let location = typ.location.to(&args.last().unwrap().location);
            Ok(Type::new(TypeKind::Application(Box::new(typ), args), location))
        }
    }

    // Parse a type in a function parameter position. e.g. `a` in `fn a b c -> d`.
    // Compared to `parse_type_arg`, this version allows implicit parameters.
    // This means we only support implicit parameters on function types currently.
    // Implicit parameters on arbitrary types like `Foo {a} b c` are not supported.
    fn parse_parameter_type(&mut self) -> Result<ParameterType> {
        match self.current_token() {
            Token::BraceLeft => {
                self.advance();
                let too_far = &[Token::Newline, Token::Indent, Token::Unindent];
                let typ = self.parse_with_recovery(Self::parse_type, Token::BraceRight, too_far)?;
                self.expect(Token::BraceRight, "a `}` to close the opening `{` from the implicit parameter type")?;
                Ok(ParameterType::implicit(typ))
            },
            _ => Ok(ParameterType::explicit(self.parse_type_arg()?)),
        }
    }

    // Parse a type in a function argument position. e.g. `a` in `Foo a b c`
    fn parse_type_arg(&mut self) -> Result<Type> {
        match self.current_token() {
            Token::IntegerType(kind) => {
                let location = self.current_token_location();
                let kind = *kind;
                self.advance();
                Ok(Type::new(TypeKind::Integer(kind), location))
            },
            Token::IntegerLiteral(value, _suffix) => {
                let location = self.current_token_location();
                let value = *value;
                self.advance();
                let kind = if value.negative || value.magnitude > u32::MAX as u64 {
                    self.diagnostics.push(Diagnostic::IntegerTooLarge {
                        value,
                        kind: crate::lexer::token::IntegerKind::U32,
                        location: location.clone(),
                    });
                    TypeKind::Error
                } else {
                    TypeKind::IntegerConstant(value.magnitude as u32)
                };
                Ok(Type::new(kind, location))
            },
            Token::FloatType(kind) => {
                let location = self.current_token_location();
                let kind = *kind;
                self.advance();
                Ok(Type::new(TypeKind::Float(kind), location))
            },
            Token::TypeName(_) => {
                let path = self.parse_type_or_impl_path_id()?;
                let location = self.current_context.path_locations[path].clone();
                Ok(Type::new(TypeKind::Named(path), location))
            },
            Token::Apostrophe => self.parse_place_type(),
            Token::Identifier(name) if name.as_str() == "_" => {
                let location = self.current_token_location();
                self.advance();
                Ok(Type::new(TypeKind::Hole, location))
            },
            Token::Pure => {
                let location = self.current_token_location();
                self.advance();
                Ok(Type::new(TypeKind::Pure, location))
            },
            Token::Identifier(_) => {
                let location = self.current_token_location();
                let name = self.parse_ident_id()?;
                Ok(Type::new(TypeKind::Variable(name), location))
            },
            Token::ParenthesisLeft => {
                let start = self.current_token_location();
                self.advance();
                let too_far = &[Token::Newline, Token::Indent, Token::Unindent];
                let typ = self.parse_with_recovery(Self::parse_type, Token::ParenthesisRight, too_far)?;
                self.expect(Token::ParenthesisRight, "a `)` to close the opening `(` from the parameter")?;
                let location = start.to(&self.previous_token_location());
                Ok(Type::new(typ.kind, location))
            },
            _ => self.expected("a type"),
        }
    }

    fn parse_comma_as_path(&mut self) -> Result<PathId> {
        if *self.current_token() == Token::Comma {
            let location = self.current_token_location();
            self.advance();
            let comma = self.operator_name(&Token::Comma);
            let components = vec![(comma, location.clone())];
            Ok(self.push_path(Path { components }, location))
        } else {
            self.expected("a `,`")
        }
    }

    /// Parses `(op)`, assuming [Self::at_operator_reference] holds
    fn parse_operator_reference(&mut self) -> Result<Name> {
        self.advance();
        let operator = self.operator_name(self.current_token());
        self.advance();
        self.expect(Token::ParenthesisRight, "a `)` to close the opening parenthesis from this operator")?;
        Ok(operator)
    }

    fn parse_type_name(&mut self) -> Result<Name> {
        match self.current_token() {
            Token::TypeName(name) => {
                let name = name.clone();
                self.advance();
                Ok(name)
            },
            // We allow all overloadable operators here like with identifiers but
            // in reality this is mostly to allow `(,)` to be the pair type.
            Token::ParenthesisLeft if self.at_operator_reference() => self.parse_operator_reference(),
            _ => self.expected("a capitalized type name"),
        }
    }

    fn parse_ident(&mut self) -> Result<Name> {
        match self.current_token() {
            Token::Identifier(name) => {
                let name = name.clone();
                self.advance();
                Ok(name)
            },
            Token::ParenthesisLeft if self.at_operator_reference() => self.parse_operator_reference(),
            _ => self.expected("an identifier"),
        }
    }

    /// Parses the field name after a `.`
    fn parse_member_name(&mut self) -> Result<Name> {
        match self.current_token() {
            Token::IntegerLiteral(value, _) => {
                let magnitude = value.magnitude;
                self.advance();
                Ok(Arc::new(magnitude.to_string()))
            },
            _ => self.parse_ident(),
        }
    }

    /// Parses the field name after a `.` in a member access, pushing it along with its location
    fn parse_member_name_id(&mut self) -> Result<NameId> {
        match self.current_token() {
            Token::IntegerLiteral(..) => {
                let location = self.current_token_location();
                let name = self.parse_member_name()?;
                Ok(self.push_name(name, location))
            },
            _ => self.parse_ident_id(),
        }
    }

    fn parse_ident_or_type_name(&mut self) -> Result<(Name, Location)> {
        match self.current_token() {
            Token::Identifier(name) => {
                let location = self.current_token_location();
                let name = name.clone();
                self.advance();
                Ok((name, location))
            },
            Token::TypeName(name) => {
                let location = self.current_token_location();
                let name = name.clone();
                self.advance();
                Ok((name, location))
            },
            Token::ParenthesisLeft if self.at_operator_reference() => {
                let start = self.current_token_location();
                let operator = self.parse_operator_reference()?;
                Ok((operator, start.to(&self.previous_token_location())))
            },
            _ => self.expected("an identifier"),
        }
    }

    /// Parse 0 or more of `parser` items
    fn many0<T>(&mut self, mut parser: impl FnMut(&mut Self) -> Result<T>) -> Vec<T> {
        let mut items = Vec::new();
        let mut last_success_position = self.token_index;
        while let Ok(item) = parser(self) {
            items.push(item);
            last_success_position = self.token_index;
        }
        self.token_index = last_success_position;
        items
    }

    /// Parse 1 or more of `parser` items
    fn many1<T>(&mut self, mut parser: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let mut items = vec![parser(self)?];
        let mut last_success_position = self.token_index;
        while let Ok(item) = parser(self) {
            items.push(item);
            last_success_position = self.token_index;
        }
        self.token_index = last_success_position;
        Ok(items)
    }

    fn delimited<T>(
        &mut self, mut parser: impl FnMut(&mut Self) -> Result<T>, delimiter: Token, allow_trailing: bool,
    ) -> Vec<T> {
        let mut items = Vec::new();
        // Some parsers consume input even on failure. Save the current position here to
        // recover to it when `parser` fails to parse.
        let mut last_success_position = self.token_index;

        match parser(self) {
            Ok(item) => items.push(item),
            Err(_) => {
                self.token_index = last_success_position;
                return items;
            },
        }

        last_success_position = self.token_index;

        while self.accept(delimiter.clone()) {
            // Update the success position to include the delimiter as well
            last_success_position = self.token_index;

            match parser(self) {
                Ok(item) => {
                    items.push(item);
                    last_success_position = self.token_index;
                },
                Err(_) if allow_trailing => break,
                Err(error) => {
                    self.report(error);
                    break;
                },
            }
        }

        self.token_index = last_success_position;
        items
    }

    /// Parse a (possibly empty) list of items separated by `separator` and terminated by `end`,
    /// allowing a trailing `separator`. The `end` token is left unconsumed so the caller can
    /// `expect` it with a context-specific error message. Parser errors from `parser` propagate
    /// via `?` (unlike [Self::delimited], which silently drops the first parse error).
    fn delimited_until<T>(
        &mut self, separator: Token, end: Token, mut parser: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<Vec<T>> {
        let mut items = Vec::new();
        if *self.current_token() == end {
            return Ok(items);
        }
        items.push(parser(self)?);
        while self.accept(separator.clone()) {
            if *self.current_token() == end {
                break;
            }
            items.push(parser(self)?);
        }
        Ok(items)
    }

    /// Fault-tolerant variant of [Self::delimited_until] for grammars where a single bad item
    /// should not lose the rest of the list (e.g. `import` / `export` lists). Parses a
    /// `item (separator item)*` sequence, stopping when the current token matches any of
    /// `terminators` (the terminator is NOT consumed). Trailing separators are allowed.
    ///
    /// Recovery:
    /// - A failed `parser` call has its error pushed to `self.diagnostics`, then one offending
    ///   token is advanced past and an optional trailing separator is consumed before retrying.
    /// - A successful parse not followed by either a separator or a terminator emits an
    ///   "expected `<sep>`" diagnostic and parsing continues as if the separator were present.
    fn delimited_until_recover<T>(
        &mut self, separator: Token, terminators: &[Token], mut parser: impl FnMut(&mut Self) -> Result<T>,
    ) -> Vec<T> {
        let is_terminator = |this: &Self| {
            *this.current_token() == Token::EndOfInput || terminators.iter().any(|t| t == this.current_token())
        };

        let mut items = Vec::new();
        loop {
            if is_terminator(self) {
                break;
            }
            match parser(self) {
                Ok(item) => items.push(item),
                Err(error) => {
                    self.report(error);
                    if is_terminator(self) {
                        break;
                    }
                    self.advance();
                    self.accept(separator.clone());
                    continue;
                },
            }
            if self.accept(separator.clone()) {
                continue;
            }
            if is_terminator(self) {
                break;
            }
            let message = format!("`{separator}` to separate items");
            let error = self.expected::<()>(message).unwrap_err();
            self.report(error);
        }
        items
    }

    /// function_parameters: function_parameter+
    fn parse_function_parameters(&mut self) -> Result<Vec<Parameter>> {
        self.many1(Self::parse_function_parameter)
    }

    /// function_parameter: implicit_function_parameter
    ///                   | '(' 'var' pattern ')'
    ///                   | function_parameter_pattern
    fn parse_function_parameter(&mut self) -> Result<Parameter> {
        if *self.current_token() == Token::BraceLeft {
            let (pattern, is_mutable) = self.parse_implicit_function_parameter()?;
            if is_mutable { Ok(Parameter::implicit_mutable(pattern)) } else { Ok(Parameter::implicit(pattern)) }
        } else if *self.current_token() == Token::ParenthesisLeft && self.peek_next_token() == &Token::Var {
            let pattern = self.with_pattern_id_and_location(|this| {
                this.advance(); // consume `(`
                this.advance(); // consume `var`
                let pattern = this.parse_with_recovery(
                    Self::parse_pattern_inner,
                    Token::ParenthesisRight,
                    &[Token::Newline, Token::Equal],
                )?;
                this.expect(Token::ParenthesisRight, "a `)` to close the opening `(` from the var parameter")?;
                Ok(pattern)
            })?;
            Ok(Parameter::mutable(pattern))
        } else {
            let pattern = self.parse_function_parameter_pattern()?;
            Ok(Parameter::new(pattern))
        }
    }

    /// implicit_function_parameter: '{' identifier '}'
    ///                            | '{' type_no_type_variable '}'
    ///                            | '{' pattern '}'
    ///                            | '{' 'var' pattern '}'
    ///
    /// Returns the parsed pattern along with whether it was declared mutable via `var`.
    fn parse_implicit_function_parameter(&mut self) -> Result<(PatternId, bool)> {
        self.expect(Token::BraceLeft, "parse_implicit_function_parameter")?;

        if self.accept(Token::Var) {
            let pattern = self.parse_pattern()?;
            self.expect(Token::BraceRight, "a `}` to close the opening `{` from the implicit parameter")?;
            return Ok((pattern, true));
        }

        let pattern = self.or(
            |this| {
                this.or(
                    |this| {
                        let name = this.parse_ident_id()?;
                        let location = this.previous_token_location();
                        this.expect(Token::BraceRight, "a `}` to close the opening `{` from the implicit parameter")?;
                        Ok(this.push_pattern(Pattern::Variable(name), location))
                    },
                    |this| {
                        let typ = this.parse_type()?;
                        let location = typ.location.clone();
                        this.expect(Token::BraceRight, "a `}` to close the opening `{` from the implicit parameter")?;
                        // Need to expand the type into a parameter with a fake name.
                        // We'll expand to: `_: typ`
                        let name = this.static_name("_");
                        let name_id = this.push_name(name, location.clone());
                        let no_name = this.push_pattern(Pattern::Variable(name_id), location.clone());
                        Ok(this.push_pattern(Pattern::TypeAnnotation(no_name, typ), location))
                    },
                )
            },
            |this| {
                let pattern = this.parse_pattern()?;
                this.expect(Token::BraceRight, "a `}` to close the opening `{` from the implicit parameter")?;
                Ok(pattern)
            },
        )?;
        Ok((pattern, false))
    }

    fn parse_pattern(&mut self) -> Result<PatternId> {
        self.with_pattern_id_and_location(Self::parse_pattern_inner)
    }

    /// An alias for `parse_or_pattern` to avoid remembering which pattern has least precedence
    fn parse_pattern_inner(&mut self) -> Result<Pattern> {
        self.parse_or_pattern()
    }

    /// or_pattern: tuple_pattern ('|' tuple_pattern)*
    fn parse_or_pattern(&mut self) -> Result<Pattern> {
        let start_span = self.current_token_span();
        let first = self.parse_tuple_pattern()?;

        if !self.at_pipe() {
            return Ok(first);
        }

        let first_end = self.previous_token_span();
        let first_location = start_span.to(&first_end).in_file(self.file_id);
        let first_id = self.push_pattern(first, first_location);
        let mut alts = vec![first_id];

        while self.at_pipe() {
            self.accept(Token::Newline);
            self.advance(); // consume `|`
            let alt = self.with_pattern_id_and_location(Self::parse_tuple_pattern)?;
            alts.push(alt);
        }

        Ok(Pattern::Or(alts))
    }

    fn parse_function_parameter_pattern(&mut self) -> Result<PatternId> {
        self.with_pattern_id_and_location(Self::parse_function_parameter_pattern_inner)
    }

    fn parse_function_parameter_pattern_inner(&mut self) -> Result<Pattern> {
        match self.current_token() {
            Token::UnitLiteral => {
                self.advance();
                Ok(Pattern::Literal(Literal::Unit))
            },
            Token::IntegerLiteral(value, kind) => {
                self.advance();
                Ok(Pattern::Literal(Literal::Integer(*value, *kind)))
            },
            Token::CharLiteral(value) => {
                self.advance();
                Ok(Pattern::Literal(Literal::Char(*value)))
            },
            Token::BooleanLiteral(value) => {
                self.advance();
                Ok(Pattern::Literal(Literal::Bool(*value)))
            },
            Token::ParenthesisLeft if self.at_operator_reference() => self.parse_ident_id().map(Pattern::Variable),
            Token::ParenthesisLeft => {
                self.advance();
                let pattern = self.parse_with_recovery(
                    Self::parse_pattern_inner,
                    Token::ParenthesisRight,
                    &[Token::Newline, Token::Equal],
                )?;
                self.expect(Token::ParenthesisRight, "a `)` to close the opening `(` from the parameter")?;
                Ok(pattern)
            },
            Token::Identifier(_) => self.parse_ident_id().map(Pattern::Variable),
            Token::TypeName(_) => {
                let path = self.parse_type_path_id()?;
                Ok(Pattern::Constructor(path, Vec::new()))
            },
            _ => self.expected("a parameter"),
        }
    }

    /// tuple_pattern: alias_pattern (',' alias_pattern)*
    ///
    /// `,` is right-associative here, matching the comma operator in expressions
    /// and the pair type in `parse_pair_type`. With three or more elements,
    /// `(a, b, c)` becomes `Pair a (Pair b c)`.
    fn parse_tuple_pattern(&mut self) -> Result<Pattern> {
        let first_start = self.current_token_span();
        let first_pattern = self.parse_alias_pattern()?;
        let first_end = self.previous_token_span();

        if *self.current_token() != Token::Comma {
            return Ok(first_pattern);
        }

        let first_location = first_start.to(&first_end).in_file(self.file_id);
        let first_id = self.push_pattern(first_pattern, first_location.clone());

        let mut elements: Vec<PatternId> = vec![first_id];
        let mut commas: Vec<(Location, PathId)> = Vec::new();

        while self.accept(Token::Comma) {
            let comma_location = self.previous_token_location();
            let components = vec![(self.operator_name(&Token::Comma), comma_location.clone())];
            let comma_path = self.push_path(Path { components }, comma_location.clone());
            commas.push((comma_location, comma_path));

            let element = self.with_pattern_id_and_location(Self::parse_alias_pattern)?;
            elements.push(element);
        }

        // Fold right-associatively: last element is the seed.
        let mut acc_id = elements.pop().expect("at least one element");
        while let (Some(lhs_id), Some((comma_location, comma_path))) = (elements.pop(), commas.pop()) {
            let lhs_location = self.current_context.pattern_locations[lhs_id].clone();
            let acc_location = self.current_context.pattern_locations[acc_id].clone();
            let pair_location = lhs_location.to(&acc_location);
            let _ = comma_location;
            let pair = Pattern::Constructor(comma_path, vec![lhs_id, acc_id]);
            acc_id = self.push_pattern(pair, pair_location);
        }

        // Return the pattern by extracting it back. The caller will re-push, but
        // we already pushed the intermediate nodes, so unwrap the outermost.
        let final_pattern = self.current_context.patterns[acc_id].clone();
        Ok(final_pattern)
    }

    /// alias_pattern: type_annotation_pattern ('@' alias_pattern)?
    ///
    /// The left-hand side of `@` must be a plain identifier, bound to the matched value.
    fn parse_alias_pattern(&mut self) -> Result<Pattern> {
        let pattern = self.parse_type_annotation_pattern()?;

        if *self.current_token() != Token::At {
            return Ok(pattern);
        }

        let Pattern::Variable(name) = pattern else {
            return self.expected("an identifier to the left of `@` in an alias pattern");
        };

        self.advance(); // consume `@`
        let rhs = self.with_pattern_id_and_location(Self::parse_alias_pattern)?;
        Ok(Pattern::Alias(name, rhs))
    }

    /// type_annotation_pattern: constructor_pattern (':' type)?
    fn parse_type_annotation_pattern(&mut self) -> Result<Pattern> {
        let start = self.current_token_span();
        let pattern = self.parse_constructor_pattern_inner()?;
        let end = self.previous_token_span();

        if self.accept(Token::Colon) {
            let location = start.to(&end).in_file(self.file_id);
            let pattern = self.push_pattern(pattern, location);
            let typ =
                self.parse_with_recovery(Self::parse_type, Token::ParenthesisRight, &[Token::Newline, Token::Equal])?;
            Ok(Pattern::TypeAnnotation(pattern, typ))
        } else {
            Ok(pattern)
        }
    }

    /// constructor_pattern: type_path function_parameter_pattern* ('..' ident?)?
    ///                    | function_parameter_pattern
    fn parse_constructor_pattern_inner(&mut self) -> Result<Pattern> {
        match self.current_token() {
            Token::TypeName(_) => {
                let path = self.parse_type_path_id()?;
                let args = self.many0(Self::parse_function_parameter_pattern);
                if self.accept(Token::Range) {
                    let name = match self.current_token() {
                        Token::Identifier(_) => Some(self.parse_ident_id()?),
                        Token::ParenthesisLeft if self.at_operator_reference() => Some(self.parse_ident_id()?),
                        _ => None,
                    };
                    return Ok(Pattern::ConstructorRest(path, args, name));
                }
                Ok(Pattern::Constructor(path, args))
            },
            _ => self.parse_function_parameter_pattern_inner(),
        }
    }

    const ASSIGNMENT_PRECEDENCE: i8 = 2;

    /// Returns the precedence of an operator along with
    /// whether or not it is right-associative.
    /// Returns None if the given Token is not an operator
    fn precedence(token: &Token, ban_comma: bool) -> Option<(i8, bool)> {
        match token {
            Token::Semicolon => Some((1, false)),
            Token::Assignment
            | Token::AddAssign
            | Token::SubAssign
            | Token::MulAssign
            | Token::DivAssign
            | Token::ModAssign => Some((Self::ASSIGNMENT_PRECEDENCE, true)),
            Token::ApplyLeft => Some((3, true)),
            Token::Comma if !ban_comma => Some((5, true)),
            Token::Or => Some((6, false)),
            Token::And => Some((7, false)),
            Token::Is => Some((8, false)),
            Token::EqualEqual
            | Token::NotEqual
            | Token::GreaterThan
            | Token::LessThan
            | Token::GreaterThanOrEqual
            | Token::Divides
            | Token::LessThanOrEqual => Some((9, false)),
            Token::Append => Some((10, false)),
            Token::Range => Some((11, false)),
            Token::Add | Token::Subtract => Some((12, false)),
            Token::Multiply | Token::Divide | Token::Modulus => Some((13, false)),
            Token::Index => Some((14, false)),
            Token::As => Some((15, false)),
            Token::ApplyRight | Token::TildeArrow => Some((16, false)),
            _ => None,
        }
    }

    /// The precedence compared against the `min_prec` floor of a trailing lambda, `do`, or
    /// `return` body. `|>` and `~>` bind tighter than other binary operators but still keep their
    /// old low floor so that `xs |> filter fn x -> x > 0 |> count` keeps `x > 0` in the lambda body
    /// while ending the body at the next `|>`.
    fn body_floor_precedence(token: &Token, prec: i8) -> i8 {
        if matches!(token, Token::ApplyRight | Token::TildeArrow) { 4 } else { prec }
    }

    /// Should we push this operator onto our operator stack and keep parsing our expression?
    /// This handles the operator precedence and associativity parts of the shunting-yard algorithm.
    fn should_continue(operator_on_stack: &Token, r_prec: i8, r_is_right_assoc: bool, ban_comma: bool) -> bool {
        let (l_prec, _) = Self::precedence(operator_on_stack, ban_comma).unwrap();

        l_prec > r_prec || (l_prec == r_prec && !r_is_right_assoc)
    }

    fn pop_operator(&mut self, operator_stack: &mut Vec<&(Token, Span)>, results: &mut Vec<ExprId>) {
        let rhs = results.pop().unwrap();
        let lhs = results.pop().unwrap();
        let location = self.expr_location(lhs).to(&self.expr_location(rhs));

        let (operator, span) = operator_stack.pop().unwrap();
        let function_location = span.in_file(self.file_id);

        if *operator == Token::Assignment {
            let assignment = self.make_assignment(lhs, rhs, location);
            results.push(assignment);
            return;
        }

        if let Some((op, op_str)) = Self::compound_assign_op(operator) {
            let path = Path::ident(self.static_name(op_str), function_location.clone());
            let path_id = self.push_path(path, function_location.clone());
            let op_expr = self.push_expr(Expr::Variable(path_id), function_location);

            let assignment = cst::Assignment { lhs, rhs, op: Some((op, op_expr)) };
            results.push(self.push_expr(Expr::Assignment(assignment), location));
            return;
        }

        let lhs = Argument::explicit(lhs);
        let rhs = Argument::explicit(rhs);

        let call = self.reserve_expr();
        let function = self.reserve_expr();

        let components = vec![(self.operator_name(operator), function_location.clone())];
        let path_id = self.push_path(Path { components }, function_location.clone());
        self.insert_expr(function, Expr::Variable(path_id), function_location);

        let call_expr = Expr::Call(Call { function, arguments: vec![lhs, rhs] });
        self.insert_expr(call, call_expr, location);
        results.push(call);
    }

    fn parse_expression(&mut self) -> Result<ExprId> {
        self.parse_expression_trailing(0, false)
    }

    fn parse_expression_trailing(&mut self, min_prec: i8, ban_do: bool) -> Result<ExprId> {
        match self.current_token() {
            Token::If => self.parse_if_expr(),
            Token::Match => self.parse_match(),
            Token::Handle => self.parse_handle(),
            Token::Move if self.starts_move_handle() => self.parse_handle(),
            Token::Loop => self.parse_loop(),
            Token::While => self.parse_while(),
            Token::For => self.parse_for(),
            Token::Break => self.parse_break(),
            Token::Continue => self.parse_continue(),
            Token::Return => self.parse_return(min_prec, ban_do),
            _ => self.parse_shunting_yard(min_prec, ban_do, false),
        }
    }

    /// Parse an arbitrary infix expression using the shunting-yard algorithm
    ///
    /// This will not parse any operators under a precedence of `min_prec`. Set to 0 to parse everything.
    /// If `ban_do` is true, `do` will not be parsed as an expression
    fn parse_shunting_yard(&mut self, min_prec: i8, ban_do: bool, ban_comma: bool) -> Result<ExprId> {
        let value = self.parse_term(min_prec, ban_do)?;

        let mut operator_stack: Vec<&(Token, Span)> = vec![];
        let mut results = vec![value];

        // loop while the next token is an operator that binds tighter than our floor
        while let Some((prec, right_associative)) = Self::precedence(self.current_token(), ban_comma) {
            let floor_prec = Self::body_floor_precedence(self.current_token(), prec);
            if floor_prec <= min_prec {
                break;
            }
            while !operator_stack.is_empty()
                && Self::should_continue(
                    &operator_stack[operator_stack.len() - 1].0,
                    prec,
                    right_associative,
                    ban_comma,
                )
            {
                self.pop_operator(&mut operator_stack, &mut results);
            }

            if *self.current_token() == Token::Is {
                self.parse_is(&mut results)?;
                continue;
            }

            operator_stack.push(self.current_token_and_span());
            self.advance();

            // Terms can contain trailing expressions (notably unparenthesized lambdas).
            // Ensure those are limited to the current precedence level too, see issue #233.
            let new_min_prec = if right_associative { floor_prec - 1 } else { floor_prec };

            // Allow `x := if ...`
            let keyword_rhs = prec == Self::ASSIGNMENT_PRECEDENCE
                && (matches!(self.current_token(), Token::If | Token::Match | Token::Handle | Token::Loop)
                    || self.starts_move_handle());
            let value = if keyword_rhs {
                self.parse_expression_trailing(new_min_prec, ban_do)?
            } else {
                self.parse_term(new_min_prec, ban_do)?
            };
            results.push(value);
        }

        while !operator_stack.is_empty() {
            assert!(results.len() >= 2);
            self.pop_operator(&mut operator_stack, &mut results);
        }

        assert!(operator_stack.is_empty());
        assert!(results.len() == 1);
        Ok(results.pop().unwrap())
    }

    /// Parse an `is` operator. Special-cased from other operators since
    /// the rhs is a pattern.
    fn parse_is(&mut self, shunting_yard_results: &mut Vec<ExprId>) -> Result<()> {
        self.advance(); // `is`
        let pattern = self.parse_pattern()?;
        let lhs = shunting_yard_results.pop().unwrap();
        let lhs_loc = self.expr_location(lhs);
        let pattern_loc = self.current_context.pattern_locations[pattern].clone();
        let location = lhs_loc.to(&pattern_loc);
        let is_expr = Expr::Is(cst::Is { lhs, pattern });
        let id = self.push_expr(is_expr, location);
        shunting_yard_results.push(id);
        Ok(())
    }

    /// term: term ':' type
    ///     | term_inner
    ///
    /// temporary: `ban_do` - if true, don't use the `do` keyword
    fn parse_term(&mut self, min_prec: i8, ban_do: bool) -> Result<ExprId> {
        let start = self.current_token_span();
        let mut lhs = self.parse_term_inner(min_prec, ban_do)?;

        while self.accept(Token::Colon) {
            let typ = self.parse_type()?;
            let end = self.previous_token_span();
            let location = start.to(&end).in_file(self.file_id);

            let expr = Expr::TypeAnnotation(cst::TypeAnnotation { lhs, rhs: typ });
            lhs = self.push_expr(expr, location);
        }
        Ok(lhs)
    }

    fn parse_term_inner(&mut self, min_prec: i8, ban_do: bool) -> Result<ExprId> {
        match self.current_token() {
            Token::Subtract | Token::Ref | Token::Mut | Token::Imm | Token::Not => {
                self.parse_left_unary(min_prec, ban_do)
            },
            _ => self.parse_function_call_or_atom(min_prec, ban_do),
        }
    }

    fn parse_left_unary(&mut self, min_prec: i8, ban_do: bool) -> Result<ExprId> {
        match self.current_token() {
            operator @ (Token::Ref | Token::Mut | Token::Imm) => {
                let kind = ReferenceKind::from_token(operator);
                let id = self.reserve_expr();

                let operator_location = self.current_token_location();
                self.advance();
                let rhs = self.parse_left_unary(min_prec, ban_do)?;
                let location = operator_location.to(&self.expr_location(rhs));

                let reference = Expr::Reference(cst::Reference { kind, rhs, implicit: false });
                self.insert_expr(id, reference, location);
                Ok(id)
            },
            operator @ (Token::Subtract | Token::Not) => {
                let call_id = self.reserve_expr();
                let function_id = self.reserve_expr();

                let operator_location = self.current_token_location();
                self.advance();
                let rhs = self.parse_left_unary(min_prec, ban_do)?;
                let location = operator_location.to(&self.expr_location(rhs));
                let rhs = Argument::explicit(rhs);

                let components = vec![(self.operator_name(operator), operator_location.clone())];
                let path_id = self.push_path(Path { components }, operator_location.clone());
                self.insert_expr(function_id, Expr::Variable(path_id), operator_location);

                let call = Expr::Call(Call { function: function_id, arguments: vec![rhs] });
                self.insert_expr(call_id, call, location);
                Ok(call_id)
            },
            _ => self.parse_function_call_or_atom(min_prec, ban_do),
        }
    }

    /// Very similar to `parse_unary` but excludes unary minus since otherwise
    /// we may parse `{function_name} -{arg}` instead of `{lhs} - {rhs}`.
    fn parse_function_arg(&mut self, min_prec: i8, ban_do: bool) -> Result<Argument> {
        let expr = match self.current_token() {
            Token::BraceLeft => {
                self.advance();
                let expr = self.parse_expression()?;
                self.expect(Token::BraceRight, "a `}` to close the opening `{` of this implicit argument")?;
                return Ok(Argument::implicit(expr));
            },
            _ => self.parse_atom(min_prec, ban_do),
        }?;
        Ok(Argument::explicit(expr))
    }

    /// An atom is a very small unit of parsing, but one that can still be divided further.
    /// In this case it is made up of quarks connected by `.` or unary expressions
    fn parse_atom(&mut self, min_prec: i8, ban_do: bool) -> Result<ExprId> {
        let mut result = self.parse_quark(min_prec, ban_do)?;

        loop {
            let token = self.current_token();
            match token {
                Token::Copy => {
                    result = self.with_expr_id_and_location(|this| {
                        let location = this.current_token_location();
                        this.advance();
                        // Transform this into a call to copy
                        let argument = Argument::explicit(result);
                        let path = Path::ident(this.static_name(".*"), location.clone());
                        let path = this.push_path(path, location.clone());
                        let function = this.push_expr(Expr::Variable(path), location);
                        Ok(Expr::Call(Call { function, arguments: vec![argument] }))
                    })?;
                },
                Token::MemberAccess => {
                    result = self.with_expr_id_and_location(|this| {
                        this.advance();
                        let member = this.parse_member_name_id().unwrap_or_else(|error| {
                            // Keep the access with an empty name so the object is still checked
                            this.report(error);
                            let end = this.previous_token_span().end;
                            let location = Span { start: end, end }.in_file(this.file_id);
                            let name = this.static_name("");
                            this.push_name(name, location)
                        });
                        Ok(Expr::MemberAccess(MemberAccess { object: result, member }))
                    })?;
                },
                Token::Index => {
                    result = self.with_expr_id_and_location(|this| {
                        // `result.[i]` gets transformed into a function call `(.[]) result i`
                        let result = Argument::explicit(result);
                        let location = this.current_token_location();
                        this.advance();
                        let index = Argument::explicit(this.parse_expression()?);
                        this.expect(Token::BracketRight, "a `]` to terminate the index expression")?;
                        let path = Path::ident(this.static_name(INDEX_OPERATOR_FUNCTION_NAME), location.clone());
                        let path = this.push_path(path, location.clone());
                        let function = this.push_expr(Expr::Variable(path), location);
                        Ok(Expr::Call(Call { function, arguments: vec![result, index] }))
                    })?;
                },
                _ => break Ok(result),
            }
        }
    }

    /// Parse an indivisible expression which is valid anywhere a value is expected
    fn parse_quark(&mut self, min_prec: i8, ban_do: bool) -> Result<ExprId> {
        match self.current_token() {
            Token::IntegerLiteral(value, kind) => {
                let (value, kind) = (*value, *kind);
                let location = self.current_token_location();
                self.advance();
                let expr = Expr::Literal(Literal::Integer(value, kind));
                Ok(self.push_expr(expr, location))
            },
            Token::StringLiteral(s) => self.parse_string(s.clone()),
            Token::CharLiteral(c) => self.parse_char(*c),
            Token::BooleanLiteral(value) => {
                let location = self.current_token_location();
                self.advance();
                let expr = Expr::Literal(Literal::Bool(*value));
                Ok(self.push_expr(expr, location))
            },
            Token::FloatLiteral(value, kind) => {
                let (value, kind) = (*value, *kind);
                let location = self.current_token_location();
                self.advance();
                let expr = Expr::Literal(Literal::Float(value, kind));
                Ok(self.push_expr(expr, location))
            },
            Token::Identifier(_) | Token::TypeName(_) => self.parse_variable(),
            token @ Token::IntegerType(_) => {
                let name = self.operator_name(token);
                let location = self.current_token_location();
                self.advance();
                let path = Path::ident(name, location.clone());
                let path = self.push_path(path, location.clone());
                Ok(self.push_expr(Expr::Variable(path), location))
            },
            token @ Token::FloatType(_) => {
                let name = self.operator_name(token);
                let location = self.current_token_location();
                self.advance();
                let path = Path::ident(name, location.clone());
                let path = self.push_path(path, location.clone());
                Ok(self.push_expr(Expr::Variable(path), location))
            },
            Token::ParenthesisLeft if self.at_operator_reference() => self.parse_variable(),
            Token::ParenthesisLeft => {
                self.advance();
                // These `too_far` tokens aren't accurate, they may appear in an expression.
                // What we really want is a recover with balanced parens such that if a mismatched
                // `]`, `)` or unindent is found we halt the recovery. `recover_to_next_newline` is
                // almost this.
                let too_far = &[Token::Newline, Token::Indent, Token::Unindent];
                let expr = self.parse_expr_with_recovery(Self::parse_expression, Token::ParenthesisRight, too_far)?;
                self.expect(Token::ParenthesisRight, "a `)` to close the opening `(` from the parameter")?;
                Ok(expr)
            },
            Token::UnitLiteral => {
                let location = self.current_token_location();
                self.advance();
                Ok(self.push_expr(Expr::Literal(Literal::Unit), location))
            },
            Token::BracketLeft => self.parse_array_literal(),
            Token::Move | Token::Fn => self.parse_lambda(min_prec, ban_do),
            Token::Do if !ban_do => self.parse_do(),
            Token::Invalid(_) => {
                // Report the lexer error and return Error to treat this as an expression value
                let location = self.current_token_location();
                let actual = self.current_token().clone();
                let error = Diagnostic::ParserExpected {
                    message: "an expression".to_string(),
                    actual,
                    location: location.clone(),
                    hint: None,
                };
                self.diagnostics.push(error);
                self.advance();
                Ok(self.push_expr(Expr::Error, location))
            },
            _ => self.expected("an expression"),
        }
    }

    /// Parse a loop expression
    /// TODO: These aren't handled currently, we just need the stdlib to parse so we return another
    /// expression.
    fn parse_loop(&mut self) -> Result<ExprId> {
        self.with_expr_id_and_location(|this| {
            this.expect(Token::Loop, "`loop` to start a loop expression")?;
            let parameters = this.many1(Self::loop_parameter)?;
            this.expect(Token::RightArrow, "`->` to separate the loop parameters from its body")?;
            let body = this.parse_block_or_expression()?;

            // Now throw everything away because we don't have a loop Cst node.
            Ok(Expr::Loop(Loop { parameters, body }))
        })
    }

    fn loop_parameter(&mut self) -> Result<LoopParameter> {
        match self.current_token() {
            Token::Identifier(_) => {
                let pattern = self.with_pattern_id_and_location(|this| this.parse_ident_id().map(Pattern::Variable))?;
                Ok(LoopParameter::Pattern(pattern))
            },
            Token::ParenthesisLeft => {
                self.advance();
                let pattern = self.with_pattern_id_and_location(|this| {
                    this.parse_with_recovery(
                        Self::parse_pattern_inner,
                        Token::ParenthesisRight,
                        &[Token::Newline, Token::Equal],
                    )
                })?;
                let parameter = if self.accept(Token::Equal) {
                    let expr = self.parse_expression()?;
                    LoopParameter::PatternAndExpr(pattern, expr)
                } else {
                    LoopParameter::Pattern(pattern)
                };
                self.expect(Token::ParenthesisRight, "`)` to close the opening `(` of this loop parameter")?;
                Ok(parameter)
            },
            Token::UnitLiteral => {
                let location = self.current_token_location();
                self.advance();
                Ok(LoopParameter::UnitLiteral(location))
            },
            _ => self.expected("an identifier or `(` to begin a loop parameter"),
        }
    }

    fn parse_lambda(&mut self, min_prec: i8, ban_do: bool) -> Result<ExprId> {
        self.with_expr_id_and_location(|this| {
            let is_move = this.accept(Token::Move);

            this.expect(Token::Fn, "`fn` to start this lambda")?;
            let parameters = this.parse_function_parameters()?;

            let return_type = if this.accept(Token::Colon) {
                Some(this.parse_with_recovery(
                    Self::parse_pair_type,
                    Token::RightArrow,
                    &[Token::Newline, Token::Indent],
                )?)
            } else {
                None
            };

            let effects = this.parse_effects_clause()?;

            this.expect(Token::RightArrow, "a `->` to separate this lambda's parameters from its body")?;
            let body_was_block = matches!(this.current_token(), Token::Indent);
            let body = this.parse_block_or_expression_trailing(min_prec, ban_do)?;
            if !body_was_block {
                this.warn_if_operator_outside_body(body, min_prec, ConfusingBodyKind::Lambda);
            }

            Ok(Expr::Lambda(Lambda { return_type, is_move, effects, ..Lambda::new(parameters, body) }))
        })
    }

    /// Warn that a trailing lambda's body may have parsed differently to what the user intended if:
    /// - min_prec != 0: otherwise the body will parse any operator & there is no surrounding expr
    /// - prec(current token) <= min_prec: an operator right after the body was not included in the body
    /// - The line number of this operator is on the same line as the end of the function's body
    fn warn_if_operator_outside_body(&mut self, body: ExprId, min_prec: i8, body_kind: ConfusingBodyKind) {
        if min_prec == 0 {
            return;
        }
        let Some((prec, _)) = Self::precedence(self.current_token(), false) else {
            return;
        };
        if Self::body_floor_precedence(self.current_token(), prec) > min_prec {
            return;
        }
        let body_location = self.expr_location(body);
        let op_span = self.current_token_span();
        if body_location.span.end.line_number != op_span.start.line_number {
            return;
        }
        let operator_location = op_span.in_file(self.file_id);
        self.diagnostics.push(Diagnostic::ConfusingOperatorAfterBody { body_kind, operator_location, body_location });
    }

    fn parse_sequence_item(&mut self) -> Result<SequenceItem> {
        let comments = self.parse_comments();
        let expr = self.parse_statement()?;
        Ok(SequenceItem { comments, expr })
    }

    /// do: `do` sequence_items
    ///   | `do` block
    fn parse_do(&mut self) -> Result<ExprId> {
        self.expect(Token::Do, "`do` to start this do expression")?;
        let start = self.previous_token_span();

        let body = match self.current_token() {
            Token::Newline if *self.peek_next_token() == Token::Indent => self.parse_block()?,
            Token::Newline => {
                self.advance();
                self.parse_sequence_items_expr()
            },
            Token::Indent => self.parse_block()?,
            _ => self.parse_expression()?,
        };

        let end = self.previous_token_span();
        let location = start.to(&end).in_file(self.file_id);
        Ok(self.push_expr(Expr::Do(cst::Do { body }), location))
    }

    /// Run the given parser, resetting to the original token position on error.
    ///
    /// Useful for parsers which parse some input, then fail without restoring the
    /// previous token index. Otherwise we could end up in a state where input was
    /// skipped and not parsed.
    fn try_<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let start_position = self.token_index;
        let diagnostic_count = self.diagnostics.len();
        let unreported_errors = self.unreported_errors;
        let exprs_len = self.current_context.exprs.len();
        let patterns_len = self.current_context.patterns.len();
        let paths_len = self.current_context.paths.len();
        let names_len = self.current_context.names.len();
        let result = f(self);
        if result.is_err() {
            self.token_index = start_position;
            self.diagnostics.truncate(diagnostic_count);
            self.unreported_errors = unreported_errors;
            // Roll back any ids the failed branch pushed into the per-item context.
            // In addition to saving space, ante-ls iterates over all of these and
            // relies on them all being in the program.
            self.current_context.exprs.truncate(exprs_len);
            self.current_context.expr_locations.truncate(exprs_len);
            self.current_context.patterns.truncate(patterns_len);
            self.current_context.pattern_locations.truncate(patterns_len);
            self.current_context.paths.truncate(paths_len);
            self.current_context.path_locations.truncate(paths_len);
            self.current_context.names.truncate(names_len);
            self.current_context.name_locations.truncate(names_len);
        }
        result
    }

    /// Try the first parser and return it if it succeeds. Otherwise, parse with the second parser.
    ///
    /// If the first parser parses part of the input successfully, the input (and errors) will be
    /// restored to the starting state before running the second parser.
    fn or<T>(
        &mut self, parser1: impl FnOnce(&mut Self) -> Result<T>, parser2: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        self.try_(parser1).or_else(|_| parser2(self))
    }

    fn parse_statement(&mut self) -> Result<ExprId> {
        self.parse_statement_trailing(0, false)
    }

    fn parse_statement_trailing(&mut self, min_prec: i8, ban_do: bool) -> Result<ExprId> {
        let start = self.current_token_span();

        if self.may_be_definition()
            && let Ok(definition) = self.try_(Self::parse_definition)
        {
            let end = self.previous_token_span();
            let location = start.to(&end).in_file(self.file_id);
            let expr = Expr::Definition(definition);
            return Ok(self.push_expr(expr, location));
        }

        self.parse_expression_trailing(min_prec, ban_do)
    }

    /// Build `lhs := rhs`. `collection.[index] := rhs` needs to resolve to the `Insert` ability so
    /// we rewrite it into a call in the form `(.[]:=) collection index rhs`.
    fn make_assignment(&mut self, lhs: ExprId, rhs: ExprId, location: Location) -> ExprId {
        if let Some((collection, index)) = self.index_call_args(lhs) {
            let path = Path::ident(self.static_name(INDEX_ASSIGN_OPERATOR_FUNCTION_NAME), location.clone());
            let path = self.push_path(path, location.clone());
            let function = self.push_expr(Expr::Variable(path), location.clone());
            let arguments = vec![Argument::explicit(collection), Argument::explicit(index), Argument::explicit(rhs)];
            return self.push_expr(Expr::Call(Call { function, arguments }), location);
        }

        self.push_expr(Expr::Assignment(cst::Assignment { lhs, rhs, op: None }), location)
    }

    /// If `expr` is exactly an index call `collection.[index]` (a call to the `(.[)` operator),
    /// return its `(collection, index)` argument expressions. Other calls (e.g. `a.*`) do not match.
    fn index_call_args(&self, expr: ExprId) -> Option<(ExprId, ExprId)> {
        let Expr::Call(call) = &self.current_context.exprs[expr] else { return None };
        if call.arguments.len() != 2 {
            return None;
        }
        let Expr::Variable(path_id) = &self.current_context.exprs[call.function] else { return None };
        let path = &self.current_context.paths[*path_id];
        (path.components.len() == 1 && path.components[0].0.as_str() == INDEX_OPERATOR_FUNCTION_NAME)
            .then(|| (call.arguments[0].expr, call.arguments[1].expr))
    }

    fn compound_assign_op(token: &Token) -> Option<(cst::CompoundAssignOp, &'static str)> {
        use cst::CompoundAssignOp;
        match token {
            Token::AddAssign => Some((CompoundAssignOp::Add, "+")),
            Token::SubAssign => Some((CompoundAssignOp::Sub, "-")),
            Token::MulAssign => Some((CompoundAssignOp::Mul, "*")),
            Token::DivAssign => Some((CompoundAssignOp::Div, "/")),
            Token::ModAssign => Some((CompoundAssignOp::Mod, "%")),
            _ => None,
        }
    }

    fn with_expr_id(&mut self, f: impl FnOnce(&mut Self) -> Result<(Expr, Location)>) -> Result<ExprId> {
        let id = self.reserve_expr();
        let (expr, location) = f(self)?;
        self.insert_expr(id, expr, location);
        Ok(id)
    }

    fn with_expr_id_and_location(&mut self, f: impl FnOnce(&mut Self) -> Result<Expr>) -> Result<ExprId> {
        self.with_expr_id(|this| this.with_location(f))
    }

    fn with_pattern_id_and_location(&mut self, f: impl FnOnce(&mut Self) -> Result<Pattern>) -> Result<PatternId> {
        let id = self.reserve_pattern();
        let (pattern, location) = self.with_location(f)?;
        self.insert_pattern(id, pattern, location);
        Ok(id)
    }

    fn parse_return(&mut self, min_prec: i8, ban_do: bool) -> Result<ExprId> {
        self.with_expr_id_and_location(|this| {
            this.expect(Token::Return, "`return` to begin a return statement")?;
            let body_was_block = matches!(this.current_token(), Token::Indent);
            let expression = this.parse_block_or_expression_trailing(min_prec, ban_do)?;
            if !body_was_block {
                this.warn_if_operator_outside_body(expression, min_prec, ConfusingBodyKind::Return);
            }
            Ok(Expr::Return(cst::Return { expression, non_local: false }))
        })
    }

    fn parse_break(&mut self) -> Result<ExprId> {
        self.with_expr_id_and_location(|this| {
            this.expect(Token::Break, "`break` to exit a loop")?;
            Ok(Expr::Break)
        })
    }

    fn parse_continue(&mut self) -> Result<ExprId> {
        self.with_expr_id_and_location(|this| {
            this.expect(Token::Continue, "`continue` to skip to the next loop iteration")?;
            Ok(Expr::Continue)
        })
    }

    fn parse_while(&mut self) -> Result<ExprId> {
        self.with_expr_id_and_location(|this| {
            this.expect(Token::While, "`while` to begin a while loop")?;
            let condition = this.parse_expr_with_recovery(
                |this| this.parse_block_or_expression_trailing(0, true),
                Token::Do,
                &[Token::Newline],
            )?;
            this.accept(Token::Newline);
            this.expect(Token::Do, "`do` to separate the condition from the body of a while loop")?;
            let body = this.parse_block_or_expression()?;
            Ok(Expr::While(cst::While { condition, body }))
        })
    }

    fn parse_for(&mut self) -> Result<ExprId> {
        self.with_expr_id_and_location(|this| {
            this.expect(Token::For, "`for` to begin a for loop")?;
            let pattern = this.parse_pattern()?;
            this.expect(Token::In, "`in` after the for-loop pattern")?;
            let iterable = this.parse_expr_with_recovery(
                |this| this.parse_expression_trailing(0, true),
                Token::Do,
                &[Token::Newline],
            )?;
            this.accept(Token::Newline);
            this.expect(Token::Do, "`do` to separate the iterated expression from the body of a for loop")?;
            let body = this.parse_block_or_expression()?;
            Ok(Expr::For(cst::For { pattern, iterable, body }))
        })
    }

    fn parse_if(&mut self, mut body: impl Copy + FnMut(&mut Self) -> Result<ExprId>) -> Result<ExprId> {
        self.with_expr_id_and_location(|this| {
            this.expect(Token::If, "a `if` to begin an if expression")?;

            let condition =
                this.parse_expr_with_recovery(Self::parse_block_or_expression, Token::Then, &[Token::Newline])?;

            this.accept(Token::Newline);
            this.expect(Token::Then, "a `then` to end this if condition")?;

            let then = this.parse_expr_with_recovery(body, Token::Else, &[Token::Newline])?;

            // If we allow an optional newline without an else, a lone `if a then b` could
            // eat the newline meant to separate two statements.
            if this.try_peek_next_token() == Some(&Token::Else) {
                this.accept(Token::Newline);
            }

            let else_ = if this.accept(Token::Else) { Some(body(this)?) } else { None };
            Ok(Expr::If(cst::If { condition, then, else_ }))
        })
    }

    fn parse_if_expr(&mut self) -> Result<ExprId> {
        self.parse_if(Self::parse_block_or_expression)
    }

    fn parse_match(&mut self) -> Result<ExprId> {
        self.with_expr_id_and_location(|this| {
            this.expect(Token::Match, "`match` to start this match expression")?;

            let expression = this.parse_expression()?;

            let cases = this.many0(|this| {
                if *this.peek_next_token() == Token::Pipe {
                    this.accept(Token::Newline);
                }

                this.expect(Token::Pipe, "a `|` to start a new pattern")?;
                let pattern = this.parse_pattern()?;
                this.expect(Token::RightArrow, "a `->` to separate the match pattern from the match branch")?;
                let branch = this.parse_block_or_expression()?;
                Ok((pattern, branch))
            });

            Ok(Expr::Match(cst::Match { expression, cases }))
        })
    }

    /// True if the current tokens are `move handle`
    fn starts_move_handle(&self) -> bool {
        *self.current_token() == Token::Move && *self.peek_next_token() == Token::Handle
    }

    fn parse_handle(&mut self) -> Result<ExprId> {
        self.with_expr_id_and_location(|this| {
            let is_move = this.accept(Token::Move);
            let handle_location = this.current_token_location();
            this.expect(Token::Handle, "`handle` to start this handle expression")?;

            let body = this.parse_block_or_expression()?;

            // Wrap the handled expression in a lambda. This will be the init function for the coroutine
            let body_location = this.current_context.expr_locations[body].clone();
            let unit_pattern = this.push_pattern(Pattern::Literal(Literal::Unit), body_location);
            let expression = this.wrap_in_handle_lambda(vec![cst::Parameter::new(unit_pattern)], body, is_move);

            let cases = this.many1(|this| {
                if *this.peek_next_token() == Token::Pipe {
                    this.accept(Token::Newline);
                }

                this.expect(Token::Pipe, "a `|` to start a new handle pattern")?;
                let pattern = this.parse_handle_pattern()?;
                this.expect(Token::RightArrow, "a `->` to separate the handle pattern from the branch body")?;
                let branch = this.parse_block_or_expression()?;

                // Wrap the branch in a lambda whose parameters are each of the pattern args followed by `resume`.
                let resume_location = this.current_context.name_locations[pattern.resume_name].clone();
                let resume_pattern = this.push_pattern(Pattern::Variable(pattern.resume_name), resume_location);
                let mut params = mapvec(&pattern.args, |arg| cst::Parameter::new(*arg));
                params.push(cst::Parameter::new(resume_pattern));

                Ok((pattern, this.wrap_in_handle_lambda(params, branch, false)))
            })?;

            // This is a holdover from when handler exprs defined named handlers. Now it is just
            // kept to make the migration to `handle` exprs easier since type checking still sets
            // the effect type as this name's type.
            let handler_name = this.static_name("$handler");
            let handler_name = this.push_name(handler_name, handle_location);

            Ok(Expr::Handle(cst::Handle { handler_name, expression, cases }))
        })
    }

    /// Wrap the body in a lambda of [cst::LambdaKind::Handle]
    fn wrap_in_handle_lambda(&mut self, parameters: Vec<cst::Parameter>, body: ExprId, is_move: bool) -> ExprId {
        let location = self.current_context.expr_locations[body].clone();
        let lambda = cst::Lambda { kind: cst::LambdaKind::Handle, is_move, ..cst::Lambda::new(parameters, body) };
        self.push_expr(Expr::Lambda(lambda), location)
    }

    fn parse_handle_pattern(&mut self) -> Result<HandlePattern> {
        let function = self.parse_value_path_id()?;
        let args = self.many0(|this| this.parse_pattern());

        // Each handle branch gets its own `resume` variable. Creating the
        // `NameId` here makes it easier to find later.
        let resume_location = self.current_context.path_locations[function].clone();
        let resume_name = self.static_name("resume");
        let resume_name = self.push_name(resume_name, resume_location);

        Ok(cst::HandlePattern { function, args, resume_name })
    }

    /// Parse a block or expression bounded by tokens (such as `then` and `else`).
    /// Expressions not bounded by other tokens should inherit the outer expression's
    /// `min_prec` and `ban_do` context to ensure trailing lambdas inherit the correct precedence.
    fn parse_block_or_expression(&mut self) -> Result<ExprId> {
        self.parse_block_or_expression_trailing(0, false)
    }

    fn parse_block_or_expression_trailing(&mut self, min_prec: i8, ban_do: bool) -> Result<ExprId> {
        match self.current_token() {
            Token::Indent => self.parse_block(),
            Token::Return => self.parse_return(min_prec, ban_do),
            _ => self.parse_statement_trailing(min_prec, ban_do),
        }
    }

    fn parse_block(&mut self) -> Result<ExprId> {
        let (expr, location) =
            self.with_location(|this| this.parse_indented(|this| Ok(Expr::Sequence(this.parse_sequence_items()))))?;
        Ok(self.push_expr(expr, location))
    }

    /// Parse zero or more sequence items separated by Newline, terminating at
    /// Unindent or end-of-input. Used both by `parse_block` and by bind-statement
    /// body absorption so both paths share identical termination/recovery logic.
    fn parse_sequence_items(&mut self) -> Vec<SequenceItem> {
        let mut statements = Vec::new();
        loop {
            if *self.current_token() == Token::Unindent || self.at_end_of_input() {
                break;
            }
            if let Some(item) = self.try_parse_or_recover_to_newline(Self::parse_sequence_item) {
                statements.push(item);
            }
            if !self.accept(Token::Newline) {
                break;
            }
        }
        statements
    }

    /// Wraps the result of `parse_sequence_items` in a Sequence expression
    fn parse_sequence_items_expr(&mut self) -> ExprId {
        let start = self.current_token_span();
        let items = self.parse_sequence_items();

        let location = if items.is_empty() {
            start.in_file(self.file_id)
        } else {
            start.to(&self.previous_token_span()).in_file(self.file_id)
        };

        self.push_expr(Expr::Sequence(items), location)
    }

    /// Create a location from the current token before running the given parse function to the
    /// current token (end exclusive) after running the given parse function.
    fn with_location<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<(T, Location)> {
        let start = self.current_token_span();
        let ret = f(self)?;
        let end = self.previous_token_span();
        Ok((ret, start.to(&end).in_file(self.file_id)))
    }

    fn parse_variable(&mut self) -> Result<ExprId> {
        let path = self.parse_value_path_id()?;
        let location = self.current_context.path_locations[path].clone();
        Ok(self.push_expr(Expr::Variable(path), location))
    }

    fn parse_function_call_or_atom(&mut self, min_prec: i8, ban_do: bool) -> Result<ExprId> {
        // Extern expressions are parsed here:
        // - Type annotations take a `function_call_or_atom` as their lhs, and we want to allow
        //   externs to be the lhs of a type annotation.
        // - Function call arguments are atoms, and we want to disallow externs from being call args.
        if let Token::Extern = self.current_token() {
            return self.parse_extern();
        }

        // A named constructor `MyType with field1 = e1, field2 = e2` starts with a type,
        // so speculatively try to parse one when at a type name. We only commit to this
        // parse if the type is followed by `with`.
        if matches!(self.current_token(), Token::TypeName(_))
            && self.may_be_named_constructor()
            && let Ok(constructor) = self.try_(|this| this.parse_named_constructor(ban_do))
        {
            return Ok(constructor);
        }

        let function = self.parse_atom(min_prec, ban_do)?;

        if let Ok(arguments) = self.many1(|this| Self::parse_function_arg(this, min_prec, ban_do)) {
            let last_arg_location = self.expr_location(arguments.last().unwrap().expr);
            let location = self.expr_location(function).to(&last_arg_location);
            let call = Expr::Call(Call { function, arguments });
            Ok(self.push_expr(call, location))
        } else {
            Ok(function)
        }
    }

    /// named_constructor: type_application 'with' constructor_fields
    fn parse_named_constructor(&mut self, ban_do: bool) -> Result<ExprId> {
        let start = self.current_token_span();
        let typ = self.parse_type_application()?;
        self.expect(Token::With, "`with` to begin this constructor's fields")?;
        let fields = self.parse_constructor_fields(ban_do)?;
        let location = start.to(&self.previous_token_span()).in_file(self.file_id);
        Ok(self.push_expr(Expr::Constructor(Constructor { typ, fields }), location))
    }

    /// constructor_fields: indent constructor_field (newline constructor_field)* unindent
    ///                   | constructor_field (',' constructor_field)*
    fn parse_constructor_fields(&mut self, ban_do: bool) -> Result<Vec<(NameId, ExprId)>> {
        if *self.current_token() == Token::Indent {
            self.parse_indented(|this| {
                Ok(this.delimited(|this| this.parse_constructor_field(false, ban_do), Token::Newline, true))
            })
        } else {
            Ok(self.delimited(|this| this.parse_constructor_field(true, ban_do), Token::Comma, true))
        }
    }

    /// constructor_field: ident parameter+ (':' typ)? '=' expression  // function sugar
    ///                  | ident '=' expression
    ///                  | ident                                       // sugar for `ident = ident`
    ///
    /// `inline` is true if this field is part of a comma-separated field list rather than
    /// a newline-separated one. Inline field values can't contain top-level commas since
    /// those separate the fields themselves.
    fn parse_constructor_field(&mut self, inline: bool, ban_do: bool) -> Result<(NameId, ExprId)> {
        let start = self.current_token_span();
        let name = self.parse_ident_id()?;

        // Function definition sugar: `field arg1 arg2 = body` desugars to a lambda,
        // mirroring `parse_function_definition`.
        // TODO: Refactor to remove this repeated code
        if let Ok(parameters) = self.try_(Self::parse_function_parameters) {
            let (return_type, effects) = self.parse_function_signature_tail()?;
            let body = if inline {
                self.parse_shunting_yard(0, ban_do, /*ban_comma:*/ true)?
            } else {
                self.parse_block_or_expression()?
            };

            let lambda = Expr::Lambda(Lambda { return_type, effects, ..Lambda::new(parameters, body) });
            let location = start.to(&self.previous_token_span()).in_file(self.file_id);
            return Ok((name, self.push_expr(lambda, location)));
        }

        if self.accept(Token::Equal) {
            let value = if inline {
                self.parse_shunting_yard(0, ban_do, /*ban_comma:*/ true)?
            } else {
                self.parse_block_or_expression()?
            };
            return Ok((name, value));
        }

        // Otherwise this is just `field`, which is sugar for `field = field`
        let name_string = self.current_context.names[name].clone();
        let location = self.current_context.name_locations[name].clone();
        let path = Path::ident(name_string, location.clone());
        let path = self.push_path(path, location.clone());
        let value = self.push_expr(Expr::Variable(path), location);
        Ok((name, value))
    }

    fn parse_char(&mut self, char: char) -> Result<ExprId> {
        let location = self.current_token_location();
        self.advance();
        Ok(self.push_expr(Expr::Literal(Literal::Char(char)), location))
    }

    /// Parse an array literal `[e0, e1, ..., eN-1]`
    fn parse_array_literal(&mut self) -> Result<ExprId> {
        let start = self.current_token_location();
        self.expect(Token::BracketLeft, "'[' to start this array literal")?;
        let elements =
            self.delimited_until(Token::Comma, Token::BracketRight, |this| this.parse_shunting_yard(0, false, true))?;
        self.expect(Token::BracketRight, "a `]` to close the opening `[` from the array literal")?;
        let location = start.to(&self.previous_token_location());
        Ok(self.push_expr(Expr::ArrayLiteral(elements), location))
    }

    fn parse_string(&mut self, contents: String) -> Result<ExprId> {
        let start_location = self.current_token_location();
        self.advance();

        if !matches!(self.current_token(), Token::Interpolate) {
            return Ok(self.push_expr(Expr::Literal(Literal::String(contents)), start_location));
        }

        let mut fragments = vec![contents];
        let mut exprs = Vec::new();

        while matches!(self.current_token(), Token::Interpolate) {
            self.advance();

            let inner = self.parse_expression()?;
            exprs.push(inner);

            self.expect(Token::BraceRight, "a closing `}` to end the string interpolation")?;

            let next_frag = match self.current_token() {
                Token::StringLiteral(s) => s.clone(),
                _ => return self.expected("a string literal continuation after `}`"),
            };
            self.advance();
            fragments.push(next_frag);
        }

        let location = start_location.to(&self.previous_token_location());
        let interpolated = cst::InterpolatedString { fragments, exprs };
        Ok(self.push_expr(Expr::InterpolatedString(interpolated), location))
    }

    fn parse_type_path_id(&mut self) -> Result<PathId> {
        let (path, location) = self.with_location(Self::parse_type_path)?;
        Ok(self.push_path(path, location))
    }

    fn parse_type_or_impl_path_id(&mut self) -> Result<PathId> {
        let (path, location) = self.with_location(Self::parse_type_or_impl_path)?;
        Ok(self.push_path(path, location))
    }

    fn parse_value_path_id(&mut self) -> Result<PathId> {
        let (path, location) = self.with_location(Self::parse_value_path)?;
        Ok(self.push_path(path, location))
    }

    /// ident_id: ident
    ///         | '(' overloadable_operator ')'
    fn parse_ident_id(&mut self) -> Result<NameId> {
        match self.current_token() {
            Token::Identifier(name) => {
                let name = name.clone();
                let location = self.current_token_location();
                self.advance();
                Ok(self.push_name(name, location))
            },
            Token::ParenthesisLeft if self.at_operator_reference() => {
                let location = self.token_location(self.token_index + 1);
                let name = self.parse_operator_reference()?;
                Ok(self.push_name(name, location))
            },
            _ => self.expected("an identifier"),
        }
    }

    fn parse_type_name_id(&mut self) -> Result<NameId> {
        let name = self.parse_type_name()?;
        let location = self.previous_token_location();
        Ok(self.push_name(name, location))
    }

    fn parse_declaration(&mut self) -> Result<Declaration> {
        let resume = match self.resume_kind_marker() {
            Some(kind) => {
                self.advance();
                kind
            },
            None => cst::ResumeKind::Scoped,
        };
        let name = self.parse_ident_id()?;
        self.expect(Token::Colon, "a `:` to separate this declaration's name from its type")?;
        let typ = self.parse_type()?;
        Ok(Declaration { name, typ, resume })
    }

    /// The once marker in front of a declaration's name, if the current token is one
    fn resume_kind_marker(&self) -> Option<cst::ResumeKind> {
        let token = |offset: usize| self.tokens.get(self.token_index + offset).map(|(token, _)| token);
        let names_declaration = matches!(token(1), Some(Token::Identifier(_) | Token::ParenthesisLeft));
        (token(0) == Some(&Token::Once) && names_declaration).then_some(cst::ResumeKind::Once)
    }

    fn parse_extern(&mut self) -> Result<ExprId> {
        self.with_expr_id_and_location(|this| {
            this.expect(Token::Extern, "`extern` to begin external declarations")?;

            let name = match this.current_token() {
                Token::StringLiteral(name) => Ok(name.clone()),
                Token::Identifier(name) => Ok(String::clone(name)),
                _ => this.expected("an identifier or string for the name of this extern")?,
            }?;
            this.advance();
            Ok(Expr::Extern(Extern { name }))
        })
    }

    fn parse_declaration_block(&mut self) -> Result<Vec<Declaration>> {
        if *self.current_token() == Token::Indent {
            self.parse_indented(|this| Ok(this.delimited(Self::parse_declaration, Token::Newline, true)))
        } else {
            Ok(vec![self.parse_declaration()?])
        }
    }

    fn parse_trait_definition(&mut self) -> Result<cst::TraitOrEffectDefinition> {
        self.expect(Token::Trait, "`trait` to start this trait definition")?;
        let name = self.parse_type_name_id()?;
        let generics = self.parse_generics(true);
        self.expect(Token::Equal, "`=` to separate this trait's signature from its body")?;
        let mut body = self.parse_declaration_block()?;
        // The marker says how handlers may use resume, and a trait member has no handlers
        for declaration in &mut body {
            if std::mem::replace(&mut declaration.resume, cst::ResumeKind::Scoped) == cst::ResumeKind::Once {
                let location = self.current_context.name_locations[declaration.name].clone();
                self.diagnostics.push(Diagnostic::ParserOnceOutsideEffect { location });
            }
        }
        Ok(cst::TraitOrEffectDefinition { name, generics, body })
    }

    /// A declaration block for effects is a possibly indented series of idents, while an effect alias
    /// is a possibly indented list of TypeNames
    fn at_declaration_block(&self) -> bool {
        let mut start = if *self.current_token() == Token::Indent { self.token_index + 1 } else { self.token_index };
        // An operation may start with a once marker
        if matches!(self.tokens.get(start), Some((Token::Once, _))) {
            start += 1;
        }
        let token = |offset: usize| self.tokens.get(start + offset).map(|(token, _)| token);

        // An operation may also be named by an operator: `(op): ...`
        let at_operator = token(0) == Some(&Token::ParenthesisLeft)
            && token(1).is_some_and(Token::is_overloadable_operator)
            && token(2) == Some(&Token::ParenthesisRight);

        let name_length = if at_operator { 3 } else { 1 };
        (at_operator || matches!(token(0), Some(Token::Identifier(_)))) && token(name_length) == Some(&Token::Colon)
    }

    /// Parses an effect definition whose body can either be a series of operations comprising the
    /// new effect or a list of existing effects, in which case this is an effect alias.
    fn parse_effect_definition(&mut self) -> Result<(NameId, TopLevelItemKind)> {
        self.expect(Token::Effect, "`effect` to start this effect definition")?;
        let name = self.parse_type_name_id()?;
        let generics = self.parse_generics(true);
        self.expect(Token::Equal, "`=` to separate this effect's signature from its body")?;

        let item = if self.at_declaration_block() {
            let body = self.parse_declaration_block()?;
            TopLevelItemKind::EffectDefinition(cst::TraitOrEffectDefinition { name, generics, body })
        } else {
            let effects = self.parse_effect_list();

            // TODO: We can't distinguish between an alias to 0 effects and a new effect of 0 operations.
            // The later is assumed here since it is more useful.
            if effects.is_empty() {
                TopLevelItemKind::EffectDefinition(cst::TraitOrEffectDefinition { name, generics, body: Vec::new() })
            } else {
                let kind = cst::TypeDefinitionKind::Effect;
                let body = cst::TypeDefinitionBody::EffectAlias(effects);
                let shared = false;
                let mutable = false;
                TopLevelItemKind::TypeDefinition(cst::TypeDefinition { shared, mutable, kind, name, generics, body })
            }
        };
        Ok((name, item))
    }

    fn parse_trait_impl(&mut self) -> Result<cst::TraitImpl> {
        self.expect(Token::Impl, "`impl` to start this trait implementation")?;

        let name = self.parse_ident_id()?;
        let parameters = self.parse_impl_parameters();

        self.accept(Token::Newline);
        self.expect(Token::Colon, "a `:` to separate this impl's name from its type")?;

        let trait_path = self.parse_type_path_id()?;
        let trait_arguments = self.many0(Self::parse_type_arg);
        self.expect(Token::With, "`with` to separate this impl's signature from its body")?;

        let body =
            mapvec(self.parse_impl_body()?, |definition| match &self.current_context.patterns[definition.pattern] {
                Pattern::Variable(name) => (*name, definition.rhs),
                _ => {
                    let location = self.current_context.pattern_locations[definition.pattern].clone();
                    let name = self.static_name("(placeholder)");
                    let name = self.push_name(name, location.clone());
                    self.diagnostics.push(Diagnostic::ParserComplexImplItemName { location });
                    (name, definition.rhs)
                },
            });
        Ok(cst::TraitImpl { name, parameters, trait_path, trait_arguments, body })
    }

    /// An impl may be a value (0 parameters) or a function (1+ parameters)
    fn parse_impl_parameters(&mut self) -> Vec<Parameter> {
        self.many0(Self::parse_function_parameter)
    }

    fn parse_impl_body(&mut self) -> Result<Vec<Definition>> {
        match self.current_token() {
            Token::Indent => {
                self.parse_indented(|this| Ok(this.delimited(Self::parse_definition, Token::Newline, true)))
            },
            _ => self.parse_definition().map(|definition| vec![definition]),
        }
    }
}
