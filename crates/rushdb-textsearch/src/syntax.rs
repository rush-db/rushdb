//! The operator syntax ([`crate::TextSyntax::Query`]), compiled to a tantivy
//! query over the index's one text field.
//!
//! Tantivy's grammar parses the string; the tree is compiled here rather
//! than by tantivy's `QueryParser`, which passes `conn*`, `connection~1` and
//! `*tion` to the analyzer as text (the analyzer drops the operator, so they
//! silently searched other terms) and reads `a AND NOT b` as `+a +(-b)`, a
//! required clause that matches nothing.
//!
//! Term-level forms match the index's terms, which are lower-cased tokens:
//!
//! - `conn*` (prefix) and `*tion`, `*nnec*`, `con*ion` (wildcards) walk the
//!   term dictionary with an automaton. A prefix visits only the terms under
//!   it; a leading `*` visits every term of the index.
//! - `connection~1`, `connection~2` (Levenshtein distance, a transposition
//!   counting 2) and `/c.che/` (a regular expression over the whole term) run
//!   an automaton over the term dictionary as well.
//!
//! Each of these unions the postings of every matching term into one bitset
//! per segment (a bit per document) and scores its hits a constant 1.

use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, EmptyQuery, FuzzyTermQuery, Occur, PhrasePrefixQuery,
    PhraseQuery, Query, RegexQuery, TermQuery,
};
use tantivy::query_grammar::{Delimiter, UserInputAst, UserInputLeaf, UserInputLiteral};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::tokenizer::{TextAnalyzer, TokenStream};
use tantivy::Term;

use crate::TextSearchError;

/// The largest edit distance `term~N` accepts.
const MAX_FUZZY_DISTANCE: u8 = 2;

/// `text` under the operator syntax, on `field` analyzed by `analyzer`.
/// `all_terms` makes an operator-less clause required instead of optional.
/// Returns the query and whether its score is constant: no term or phrase
/// outside an exclusion, so every hit scores alike (or by the sum of a few
/// constants) and ties between hits carry no relevance.
pub(crate) fn compile(
    text: &str,
    field: Field,
    analyzer: TextAnalyzer,
    all_terms: bool,
) -> Result<(Box<dyn Query>, bool), TextSearchError> {
    let ast = tantivy::query_grammar::parse_query(text)
        .map_err(|_| TextSearchError::InvalidQuery(format!("syntax error in `{text}`")))?;
    let mut compiler = Compiler {
        field,
        analyzer,
        default_occur: if all_terms {
            Occur::Must
        } else {
            Occur::Should
        },
    };
    Ok(match compiler.ast(ast)? {
        None => (Box::new(EmptyQuery), true),
        Some(query) => {
            let constant = !query.scored();
            (query.into_query(), constant)
        }
    })
}

/// A leaf's query, and whether it scores by term statistics.
type Leaf = (Box<dyn Query>, bool);

/// A compiled subtree.
enum Compiled {
    /// A query, and whether it scores by term statistics (BM25) rather than
    /// a constant.
    Query(Box<dyn Query>, bool),
    /// Every document except those matching any of these: a clause of only
    /// negations. Kept apart so that a required one joins its parent's
    /// exclusions (`a AND NOT b` is `+a -b`).
    Excluding(Vec<Box<dyn Query>>),
}

impl Compiled {
    fn scored(&self) -> bool {
        matches!(self, Self::Query(_, true))
    }

    fn into_query(self) -> Box<dyn Query> {
        match self {
            Self::Query(query, _) => query,
            Self::Excluding(excluded) => Box::new(BooleanQuery::new(
                std::iter::once((Occur::Must, Box::new(AllQuery) as Box<dyn Query>))
                    .chain(excluded.into_iter().map(|query| (Occur::MustNot, query)))
                    .collect(),
            )),
        }
    }
}

struct Compiler {
    field: Field,
    analyzer: TextAnalyzer,
    default_occur: Occur,
}

impl Compiler {
    fn ast(&mut self, ast: UserInputAst) -> Result<Option<Compiled>, TextSearchError> {
        match ast {
            UserInputAst::Clause(children) => {
                let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
                let mut scored = false;
                for (occur, child) in children {
                    let occur = occur.unwrap_or(self.default_occur);
                    match self.ast(child)? {
                        None => {}
                        Some(Compiled::Excluding(excluded)) if occur == Occur::Must => clauses
                            .extend(excluded.into_iter().map(|query| (Occur::MustNot, query))),
                        Some(compiled) => {
                            // An excluded clause matches, but never scores.
                            scored |= occur != Occur::MustNot && compiled.scored();
                            clauses.push((occur, compiled.into_query()));
                        }
                    }
                }
                Ok(if clauses.is_empty() {
                    None
                } else if clauses.iter().all(|(occur, _)| *occur == Occur::MustNot) {
                    Some(Compiled::Excluding(
                        clauses.into_iter().map(|(_, query)| query).collect(),
                    ))
                } else {
                    Some(Compiled::Query(
                        Box::new(BooleanQuery::new(clauses)),
                        scored,
                    ))
                })
            }
            UserInputAst::Boost(ast, boost) => Ok(self.ast(*ast)?.map(|compiled| {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "tantivy scores are f32; the parser reads the boost as f64"
                )]
                let boost = boost.0 as f32;
                let scored = compiled.scored();
                Compiled::Query(
                    Box::new(BoostQuery::new(compiled.into_query(), boost)),
                    scored,
                )
            })),
            UserInputAst::Leaf(leaf) => Ok(self
                .leaf(*leaf)?
                .map(|(query, scored)| Compiled::Query(query, scored))),
        }
    }

    /// The leaf's query, and whether it scores by term statistics.
    fn leaf(&mut self, leaf: UserInputLeaf) -> Result<Option<Leaf>, TextSearchError> {
        match leaf {
            UserInputLeaf::Literal(literal) => {
                if literal.field_name.is_some() {
                    return Err(field_refused());
                }
                self.literal(literal)
            }
            UserInputLeaf::All => Ok(Some((Box::new(AllQuery), false))),
            UserInputLeaf::Regex { field, pattern } => {
                if field.is_some() {
                    return Err(field_refused());
                }
                let query = RegexQuery::from_pattern(&pattern, self.field).map_err(|error| {
                    TextSearchError::InvalidQuery(format!("invalid regular expression: {error}"))
                })?;
                Ok(Some((Box::new(query), false)))
            }
            UserInputLeaf::Range { field: Some(_), .. }
            | UserInputLeaf::Set { field: Some(_), .. }
            | UserInputLeaf::Exists { .. } => Err(field_refused()),
            UserInputLeaf::Range { .. } | UserInputLeaf::Set { .. } => {
                Err(TextSearchError::InvalidQuery(
                    "term ranges and `IN [...]` sets are not supported; use a prefix (`conn*`), \
                     a wildcard (`*tion`) or a regular expression (`/c.che/`)"
                        .into(),
                ))
            }
        }
    }

    fn literal(&mut self, literal: UserInputLiteral) -> Result<Option<Leaf>, TextSearchError> {
        let UserInputLiteral {
            phrase,
            delimiter,
            slop,
            prefix,
            ..
        } = literal;
        if delimiter == Delimiter::None {
            // The grammar leaves `*` and `~` of a bare word in its text.
            if let Some(query) = self.term_pattern(&phrase)? {
                return Ok(Some((query, false)));
            }
        }
        let mut terms: Vec<(usize, Term)> = Vec::new();
        let mut stream = self.analyzer.token_stream(&phrase);
        while stream.advance() {
            let token = stream.token();
            terms.push((
                token.position,
                Term::from_field_text(self.field, &token.text),
            ));
        }
        Ok(match (terms.len(), prefix) {
            (0, _) => None,
            // `"conn"*`: the prefix of one term.
            (1, true) => Some((
                prefix_query(self.field, terms[0].1.value().as_str())?,
                false,
            )),
            (1, false) => Some((
                Box::new(TermQuery::new(
                    terms.remove(0).1,
                    IndexRecordOption::WithFreqs,
                )),
                true,
            )),
            (_, true) => Some((Box::new(PhrasePrefixQuery::new_with_offset(terms)), true)),
            (_, false) => Some((
                Box::new(PhraseQuery::new_with_offset_and_slop(terms, slop)),
                true,
            )),
        })
    }

    /// A bare word with a fuzzy (`~N`) or wildcard (`*`) operator, or `None`
    /// for a plain word. `\*` is the character `*`, not a wildcard.
    fn term_pattern(&mut self, word: &str) -> Result<Option<Box<dyn Query>>, TextSearchError> {
        // Fuzzy is a word, `~` and one digit; any other `~` (`foo~`, `~user`,
        // `5~10`, `a~b`) is text, which the analyzer splits as before.
        let fuzzy = word
            .strip_suffix(|c: char| c.is_ascii_digit())
            .and_then(|rest| rest.strip_suffix('~'))
            .filter(|stem| !stem.is_empty());
        if let Some(stem) = fuzzy {
            let digit = word.as_bytes()[word.len() - 1] - b'0';
            if digit > MAX_FUZZY_DISTANCE {
                return Err(TextSearchError::InvalidQuery(format!(
                    "`{word}`: a fuzzy term is `word~1` or `word~2` (the edit distance, at \
                     most {MAX_FUZZY_DISTANCE})"
                )));
            }
            if stem.contains('*') {
                return Err(TextSearchError::InvalidQuery(format!(
                    "`{word}`: a fuzzy term cannot also be a wildcard"
                )));
            }
            let term = self.one_term(stem, word, "a fuzzy term")?;
            return Ok(Some(Box::new(FuzzyTermQuery::new(term, digit, false))));
        }
        let mut pattern = String::new();
        let mut wildcard = false;
        // A term is lower-cased letters and digits, so they need no escaping
        // in the pattern, and any other character could match no term. The
        // per-character lower-casing and the letters-and-digits test stand in
        // for the index's analyzer (tantivy's default: split on anything but
        // `char::is_alphanumeric`, then lower-case each character); change
        // them with it.
        let mut one_word = true;
        let mut letters = 0usize;
        let mut chars = word.chars();
        while let Some(character) = chars.next() {
            let character = match character {
                '*' => {
                    wildcard = true;
                    pattern.push_str(".*");
                    continue;
                }
                '\\' => chars.next().unwrap_or('\\'),
                _ => character,
            };
            one_word &= character.is_alphanumeric();
            letters += 1;
            pattern.extend(character.to_lowercase());
        }
        if !wildcard {
            return Ok(None);
        }
        if !one_word || letters == 0 {
            return Err(TextSearchError::InvalidQuery(format!(
                "`{word}`: a wildcard term is one word, letters and digits with `*`"
            )));
        }
        if let Some(stem) = pattern
            .strip_suffix(".*")
            .filter(|stem| !stem.contains('*'))
        {
            return Ok(Some(prefix_query(self.field, Some(stem))?));
        }
        RegexQuery::from_pattern(&pattern, self.field)
            .map(|query| Some(Box::new(query) as Box<dyn Query>))
            .map_err(|error| TextSearchError::InvalidQuery(format!("`{word}`: {error}")))
    }

    /// The one term `text` analyzes to.
    fn one_term(&mut self, text: &str, word: &str, what: &str) -> Result<Term, TextSearchError> {
        let mut stream = self.analyzer.token_stream(text);
        let mut terms = Vec::new();
        while stream.advance() {
            terms.push(Term::from_field_text(self.field, &stream.token().text));
        }
        match <[Term; 1]>::try_from(terms) {
            Ok([term]) if text.chars().all(char::is_alphanumeric) => Ok(term),
            _ => Err(TextSearchError::InvalidQuery(format!(
                "`{word}`: {what} is one word of letters and digits"
            ))),
        }
    }
}

/// Every term starting with `stem` (already analyzed).
fn prefix_query(field: Field, stem: Option<&str>) -> Result<Box<dyn Query>, TextSearchError> {
    let stem = stem.ok_or_else(|| TextSearchError::Internal("a text term is not text".into()))?;
    RegexQuery::from_pattern(&format!("{stem}.*"), field)
        .map(|query| Box::new(query) as Box<dyn Query>)
        .map_err(|error| TextSearchError::InvalidQuery(error.to_string()))
}

fn field_refused() -> TextSearchError {
    TextSearchError::InvalidQuery(
        "only the indexed text can be searched; a `field:` prefix is not accepted".into(),
    )
}
