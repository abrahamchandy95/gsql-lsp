//! Semantic tokens: resolved identifiers, plus (optionally) lexical tokens.

use std::hash::{Hash, Hasher};

use crate::analysis::{Reference, Role, SymbolKind};
use crate::features::Snapshot;
use crate::features::resolve::{self, Target};
use crate::lsp::types::Range;
use crate::syntax::{self, kind};
use crate::text::{PositionEncoding, Span};

pub const TOKEN_TYPES: &[&str] = &[
    "namespace",
    "type",
    "class",
    "struct",
    "parameter",
    "variable",
    "property",
    "function",
    "method",
    "keyword",
    "comment",
    "string",
    "number",
    "operator",
];

/// The modifiers of the LSP specification that the server uses, and one of
/// GSQL's own: `vertexSet` marks the vertex sets of a query (`Friends` in
/// `Friends = SELECT ...` and in `FROM Friends:f`), which are variables like
/// any other to an editor that does not know the modifier.
pub const TOKEN_MODIFIERS: &[&str] = &[
    "declaration",
    "readonly",
    "static",
    "defaultLibrary",
    "modification",
    "vertexSet",
];

mod ty {
    pub const NAMESPACE: u32 = 0;
    pub const TYPE: u32 = 1;
    pub const CLASS: u32 = 2;
    pub const STRUCT: u32 = 3;
    pub const PARAMETER: u32 = 4;
    pub const VARIABLE: u32 = 5;
    pub const PROPERTY: u32 = 6;
    pub const FUNCTION: u32 = 7;
    pub const METHOD: u32 = 8;
    pub const KEYWORD: u32 = 9;
    pub const COMMENT: u32 = 10;
    pub const STRING: u32 = 11;
    pub const NUMBER: u32 = 12;
    pub const OPERATOR: u32 = 13;
}

mod modifier {
    pub const DECLARATION: u32 = 1 << 0;
    pub const READONLY: u32 = 1 << 1;
    pub const STATIC: u32 = 1 << 2;
    pub const DEFAULT_LIBRARY: u32 = 1 << 3;
    pub const MODIFICATION: u32 = 1 << 4;
    pub const VERTEX_SET: u32 = 1 << 5;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Token {
    span: Span,
    kind: u32,
    modifiers: u32,
}

fn kind_token(kind: SymbolKind) -> (u32, u32) {
    use SymbolKind as K;
    match kind {
        K::Graph | K::Package => (ty::NAMESPACE, 0),
        K::VertexType => (ty::CLASS, 0),
        K::EdgeType => (ty::STRUCT, 0),
        K::TupleType | K::AccumulatorType | K::Exception => (ty::TYPE, 0),
        K::Attribute | K::TupleField => (ty::PROPERTY, 0),
        K::Query | K::LoadingJob | K::SchemaChangeJob => (ty::FUNCTION, 0),
        K::Parameter => (ty::PARAMETER, 0),
        K::Alias | K::LoopVariable => (ty::VARIABLE, modifier::READONLY),
        K::GlobalAccumulator => (ty::VARIABLE, modifier::STATIC),
        K::LocalAccumulator => (ty::PROPERTY, modifier::STATIC),
        K::VertexSet => (ty::VARIABLE, modifier::VERTEX_SET),
        K::Variable
        | K::File
        | K::Table
        | K::FilenameVariable
        | K::Header
        | K::LineFilter
        | K::TempTable
        | K::TempColumn
        | K::DataSource => (ty::VARIABLE, 0),
    }
}

fn role_token(role: &Role) -> (u32, u32) {
    match role {
        Role::VertexType | Role::VertexSource | Role::SchemaType => {
            (ty::CLASS, 0)
        }
        Role::EdgeType | Role::EdgeSource => (ty::STRUCT, 0),
        Role::Graph => (ty::NAMESPACE, 0),
        Role::Query | Role::Job | Role::Function => (ty::FUNCTION, 0),
        Role::TupleType | Role::Exception => (ty::TYPE, 0),
        Role::TupleField(_) | Role::Attribute(_) => (ty::PROPERTY, 0),
        Role::Method(_) => (ty::METHOD, 0),
        Role::GlobalAccumulator => (ty::VARIABLE, modifier::STATIC),
        Role::LocalAccumulator => (ty::PROPERTY, modifier::STATIC),
        Role::Value
        | Role::Alias
        | Role::JobLocal
        | Role::JobFile(_)
        | Role::TempColumn(_) => (ty::VARIABLE, 0),
    }
}

fn reference_token(snapshot: &Snapshot, reference: &Reference) -> Token {
    let (kind, mut modifiers) = match resolve::target(snapshot, reference) {
        Some(Target::Local(id)) => {
            kind_token(snapshot.analysis.symbols[id].kind)
        }
        Some(Target::Global(key)) => kind_token(key.kind),
        Some(Target::Function(_)) => {
            (ty::FUNCTION, modifier::DEFAULT_LIBRARY)
        }
        Some(Target::Method(_)) => (ty::METHOD, modifier::DEFAULT_LIBRARY),
        Some(Target::Constant(..)) => {
            (ty::VARIABLE, modifier::READONLY | modifier::DEFAULT_LIBRARY)
        }
        None => role_token(&reference.role),
    };
    if reference.declaration {
        modifiers |= modifier::DECLARATION;
    } else if reference.write {
        modifiers |= modifier::MODIFICATION;
    }
    Token {
        span: reference.span,
        kind,
        modifiers,
    }
}

fn lexical_tokens(snapshot: &Snapshot, out: &mut Vec<Token>) {
    let mut cursor = snapshot.root().walk();
    // Each node, and whether its parent is a type.
    let mut stack = vec![(snapshot.root(), false)];
    while let Some((node, in_type)) = stack.pop() {
        let kind = node.kind_id();
        let token = match kind {
            kind::COMMENT => Some((ty::COMMENT, 0)),
            kind::STRING | kind::COLUMN_REFERENCE | kind::FILE_INCLUDE => {
                Some((ty::STRING, 0))
            }
            kind::INTEGER | kind::FLOAT => Some((ty::NUMBER, 0)),
            kind::BOOLEAN | kind::NULL => Some((ty::KEYWORD, 0)),
            kind::ACCUMULATOR_KIND => {
                Some((ty::TYPE, modifier::DEFAULT_LIBRARY))
            }
            kind if syntax::is_name_kind(kind) => continue,
            _ if syntax::is_keyword(node) => Some(if in_type {
                (ty::TYPE, modifier::DEFAULT_LIBRARY)
            } else {
                (ty::KEYWORD, 0)
            }),
            _ if !node.is_named() && node.child_count() == 0 => {
                let text = node.kind();
                let is_operator = !text.is_empty()
                    && text
                        .bytes()
                        .all(|b| b"=+-*/%<>!&|^~'".contains(&b));
                is_operator.then_some((ty::OPERATOR, 0))
            }
            _ => None,
        };
        match token {
            Some((kind, modifiers)) => out.push(Token {
                span: Span::of(node),
                kind,
                modifiers,
            }),
            None => {
                let is_type = matches!(
                    kind,
                    kind::PRIMITIVE_TYPE
                        | kind::VERTEX_TYPE
                        | kind::EDGE_TYPE
                        | kind::COLLECTION_TYPE
                        | kind::TUPLE_TYPE
                        | kind::FILE_TYPE
                );
                // Reversed, so the first child is popped first.
                let at = stack.len();
                let children = node.children(&mut cursor);
                stack.extend(children.map(|child| (child, is_type)));
                stack[at..].reverse();
            }
        }
    }
}

fn collect(snapshot: &Snapshot) -> Vec<Token> {
    // A `$"col"` is one string token.
    let mut tokens: Vec<Token> = (snapshot.analysis.references.iter())
        .filter(|r| r.declaration || !matches!(r.role, Role::TempColumn(_)))
        .map(|r| reference_token(snapshot, r))
        .collect();
    if snapshot.config.semantic_tokens_lexical {
        lexical_tokens(snapshot, &mut tokens);
    }
    tokens.sort_by_key(|t| (t.span.start, t.span.end));
    // Drop overlaps (e.g. a reverse edge name inside its string literal),
    // keeping the narrower (more specific) token.
    tokens.dedup_by(|token, kept| {
        let overlaps = token.span.start < kept.span.end;
        if overlaps && token.span.len() < kept.span.len() {
            *kept = *token;
        }
        overlaps
    });
    tokens
}

/// Encodes tokens in the LSP relative format, splitting multi-line tokens.
fn encode(
    snapshot: &Snapshot,
    tokens: &[Token],
    range: Option<Range>,
) -> Vec<u32> {
    let text = snapshot.text();
    let lines = &snapshot.source.lines;
    let mut data = Vec::with_capacity(tokens.len() * 5);
    let (mut previous_line, mut previous_start) = (0u32, 0u32);
    // Tokens are sorted and disjoint: skip those before `range`, and stop
    // at the line after it.
    let (tokens, after) = match range {
        Some(range) => {
            let from = snapshot.offset(range.start);
            let first = tokens.partition_point(|t| t.span.end <= from);
            let after = lines.line_start(range.end.line as usize + 1);
            (&tokens[first..], after)
        }
        None => (tokens, usize::MAX),
    };
    for token in tokens {
        if token.span.start >= after {
            break;
        }
        let mut start = token.span.start;
        while start < token.span.end {
            let line = lines.line_of(start);
            let end = token
                .span
                .end
                .min(lines.line_end(text, line).max(start));
            let start_position = snapshot.position(start);
            let next_line_start = lines.line_start(line + 1);
            let within = range.is_none_or(|r| r.contains(start_position));
            let piece = &text[start..end];
            let length = match snapshot.encoding {
                PositionEncoding::Utf8 => piece.len(),
                _ if piece.is_ascii() => piece.len(),
                PositionEncoding::Utf16 => piece.encode_utf16().count(),
                PositionEncoding::Utf32 => piece.chars().count(),
            } as u32;
            if within && length > 0 {
                let delta_line = start_position.line - previous_line;
                let delta_start = if delta_line == 0 {
                    start_position.character - previous_start
                } else {
                    start_position.character
                };
                data.extend([
                    delta_line,
                    delta_start,
                    length,
                    token.kind,
                    token.modifiers,
                ]);
                previous_line = start_position.line;
                previous_start = start_position.character;
            }
            if next_line_start <= start {
                break;
            }
            start = next_line_start;
        }
    }
    data
}

pub fn semantic_tokens(
    snapshot: &Snapshot,
    range: Option<Range>,
) -> Vec<u32> {
    let tokens = collect(snapshot);
    encode(snapshot, &tokens, range)
}

/// `semantic_tokens`, and a hash of all the document's tokens (whatever the
/// range): while the text and this hash stay the same, so does the answer.
pub fn semantic_tokens_and_hash(
    snapshot: &Snapshot,
    range: Option<Range>,
) -> (Vec<u32>, u64) {
    let tokens = collect(snapshot);
    (encode(snapshot, &tokens, range), hash_of(&tokens))
}

/// The hash that `semantic_tokens_and_hash` would return now.
pub fn tokens_hash(snapshot: &Snapshot) -> u64 {
    hash_of(&collect(snapshot))
}

fn hash_of(tokens: &[Token]) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    tokens.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::test_support::Fixture;

    fn decode(data: &[u32]) -> Vec<(u32, u32, u32, &'static str, u32)> {
        let mut line = 0;
        let mut start = 0;
        data.chunks(5)
            .map(|chunk| {
                if chunk[0] > 0 {
                    start = 0;
                }
                line += chunk[0];
                start += chunk[1];
                (
                    line,
                    start,
                    chunk[2],
                    TOKEN_TYPES[chunk[3] as usize],
                    chunk[4],
                )
            })
            .collect()
    }

    #[test]
    fn classifies_identifiers() {
        let fixture = Fixture::new(
            "CREATE VERTEX Person (PRIMARY_ID id STRING)\nCREATE QUERY q(INT k) {\n  SumAccum<INT> @@n;\n  S = {Person.*};\n  @@n += abs(k);\n}\n",
        );
        let tokens = decode(&semantic_tokens(&fixture.snapshot(), None));
        let kinds: Vec<&str> = tokens.iter().map(|t| t.3).collect();
        assert_eq!(
            kinds,
            vec![
                "class",
                "property",
                "function",
                "parameter",
                "variable",
                "variable",
                "class",
                "variable",
                "function",
                "parameter"
            ]
        );
        // `@@n` is static; `abs` comes from the default library.
        assert_eq!(tokens[4].4 & modifier::STATIC, modifier::STATIC);
        assert_eq!(
            tokens[8].4 & modifier::DEFAULT_LIBRARY,
            modifier::DEFAULT_LIBRARY
        );
    }

    #[test]
    fn marks_vertex_sets_and_no_other_variable() {
        let text = "CREATE VERTEX Person (PRIMARY_ID id STRING)\nCREATE UNDIRECTED EDGE Knows (FROM Person, TO Person)\nCREATE QUERY q(VERTEX<Person> p) {\n  INT n = 0;\n  SumAccum<INT> @@total;\n  Start = {p};\n  Next = SELECT t FROM Start:s -(Knows:e)- Person:t ACCUM @@total += 1;\n  n = Next.size();\n  PRINT Next, n;\n}\n";
        let fixture = Fixture::new(text);
        let lines: Vec<&str> = text.lines().collect();
        // Every variable of the query, and whether it is marked as a vertex set.
        let variables: Vec<(&str, bool)> =
            decode(&semantic_tokens(&fixture.snapshot(), None))
                .iter()
                .filter(|t| t.3 == "variable")
                .map(|t| {
                    let (start, end) = (t.1 as usize, (t.1 + t.2) as usize);
                    (
                        &lines[t.0 as usize][start..end],
                        t.4 & modifier::VERTEX_SET != 0,
                    )
                })
                .collect();
        let names = |marked: bool| -> Vec<&str> {
            let mut names: Vec<&str> = variables
                .iter()
                .filter(|(_, is_set)| *is_set == marked)
                .map(|(name, _)| *name)
                .collect();
            names.sort_unstable();
            names
        };
        // Where they are declared, after FROM, and where they are read.
        assert_eq!(names(true), ["Next", "Next", "Next", "Start", "Start"]);
        // A local variable, an accumulator and the aliases of a pattern are not.
        let mut others = names(false);
        others.dedup();
        assert_eq!(others, ["@@total", "e", "n", "s", "t"]);
    }

    #[test]
    fn splits_multiline_lexical_tokens() {
        let mut fixture = Fixture::new("/* a\n   b */\nLS\n");
        fixture.config.semantic_tokens_lexical = true;
        let tokens = decode(&semantic_tokens(&fixture.snapshot(), None));
        assert_eq!(
            tokens,
            vec![
                (0, 0, 4, "comment", 0),
                (1, 0, 7, "comment", 0),
                (2, 0, 2, "keyword", 0)
            ]
        );
    }

    #[test]
    fn methods_of_collections_are_default_library() {
        let fixture = Fixture::new(
            "CREATE QUERY q(SET<STRING> ss, MAP<STRING, INT> m) {\n  PRINT ss.contains(\"a\"), m.containsKey(\"a\"), ss.foo();\n}\n",
        );
        let tokens = decode(&semantic_tokens(&fixture.snapshot(), None));
        let methods: Vec<(u32, bool)> = tokens
            .iter()
            .filter(|t| t.3 == "method")
            .map(|t| (t.2, t.4 & modifier::DEFAULT_LIBRARY != 0))
            .collect();
        // `foo` is not a built-in.
        assert_eq!(methods, vec![(8, true), (11, true), (3, false)]);
    }
}
