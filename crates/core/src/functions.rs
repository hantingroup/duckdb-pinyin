//! The SQL functions over `PINYIN`.

use super::pinyin::{self, Pattern};
use duckdb_neo::{
    AsDuckDB, DuckDBType, Error, Parameters, QueryParameter, Result,
    connection::Context,
    data_chunk::VectorCollection,
    extension::Extension,
    logical_type::LogicalType,
    scalar::{ScalarCallbacks, ScalarFunctionBuilder},
    signature::{FunctionDocumentationBuilder, FunctionParameter, SignatureBuilder},
    types::List,
    vector::{RowReader, RowWriter, Unknown, Vector},
};

/// The category the extension's functions are documented under in `duckdb_functions()`.
const CATEGORY: &str = "pinyin";

/// The shape of a compiled pattern, as SQL sees it:
/// `STRUCT(mask USMALLINT, value USMALLINT)`.
#[derive(Clone, Copy, Debug, AsDuckDB)]
#[duckdb(reader, writer)]
struct PatternParts {
    mask: u16,
    value: u16,
}

/// Register the three functions:
///
/// ```text
/// pinyin_match(PINYIN,   VARCHAR) -> BOOLEAN                             one syllable
/// pinyin_match(PINYIN[], VARCHAR) -> BOOLEAN                             a sequence of them
/// pinyin_pattern(VARCHAR) -> STRUCT(mask USMALLINT, value USMALLINT)     what a pattern compiles to
/// ```
///
/// `pinyin_pattern` is the fast path: its argument is a literal, so it has no
/// column in it and DuckDB folds the whole call away at optimize time, leaving
/// the `(value & mask) = constant` it returns as ordinary bitwise SQL.
///
/// A bare `USMALLINT[]` reaches the second overload through the implicit
/// `USMALLINT[] -> PINYIN[]` cast registered in `lib.rs`, so there is no third
/// overload for it — and there must not be one. Overload resolution asks each
/// candidate for the cost of casting the argument to its parameter, and that
/// cast is registered at cost 0, the same as the exact match `USMALLINT[] ->
/// USMALLINT[]` would be. Two candidates at equal cost is an ambiguity error, so
/// spelling the same overload out a second time would not widen what binds — it
/// would make the call stop binding at all.
pub fn register(extension: &Extension, pinyin: &LogicalType) -> Result<()> {
    let varchar = String::logical_type(extension)?;
    let boolean = bool::logical_type(extension)?;

    // `PINYIN[]` is `LIST(PINYIN)`, built from the aliased handle so the
    // element type is the registered one rather than a bare USMALLINT.
    let pinyin_param: &dyn QueryParameter = pinyin;
    let list = LogicalType::create(extension, "LIST", Parameters::positional(&[pinyin_param]))?;

    let parts = PatternParts::logical_type(extension)?;

    ScalarFunctionBuilder::new(
        "pinyin_match",
        SignatureBuilder::new()
            .param(FunctionParameter::with_type("pinyin", pinyin.clone()))
            .param(FunctionParameter::with_type("pattern", varchar.clone()))
            .return_type(boolean.clone())
            .documentation(
                FunctionDocumentationBuilder::new()
                    .description(
                        "Match one PINYIN syllable against a pattern. A pattern is a written syllable with any part replaced by a wildcard: `p?` (声母 p), `?ang` (韵母 ang), `zhong1`, `*`, `/` (零声母), `&` (伪声母 R).",
                    )
                    .add_example("", "SELECT pinyin_match('zhong1'::PINYIN, 'zhong')")
                    .add_category(CATEGORY),
            ),
        PinyinMatch,
    )
    .register(extension)?;

    ScalarFunctionBuilder::new(
        "pinyin_match",
        SignatureBuilder::new()
            .param(FunctionParameter::with_type("pinyin", list.clone()))
            .param(FunctionParameter::with_type("pattern", varchar.clone()))
            .return_type(boolean.clone())
            .documentation(
                FunctionDocumentationBuilder::new()
                    .description(
                        "Match a sequence of PINYIN syllables against a whitespace-separated pattern. `*` is one free syllable, `**` any run of them.",
                    )
                    .add_example("", "SELECT pinyin_match(['zhong1', 'guo2']::PINYIN[], 'zhong ** guo')")
                    .add_category(CATEGORY),
            ),
        PinyinMatchList,
    )
    .register(extension)?;

    ScalarFunctionBuilder::new(
        "pinyin_pattern",
        SignatureBuilder::new()
            .param(FunctionParameter::with_type("pattern", varchar))
            .return_type(parts)
            .documentation(
                FunctionDocumentationBuilder::new()
                    .description(
                        "Compile a pinyin pattern into the mask and constant of its single masked compare, `(value & mask) = value`. A literal call folds away at optimize time.",
                    )
                    .add_example("", "SELECT pinyin_pattern('?ang')")
                    .add_category(CATEGORY),
            ),
        PinyinPattern,
    )
    .register(extension)
}

/// The last pattern compiled, so that a query repeating one literal does not
/// compile it once for every row it is compared against.
///
/// Compiling is the expensive half of matching, and a query puts the same
/// pattern on every row, so the last one is almost always the next one. The
/// reader hands out the pattern as a `&str` borrowed from the vector, so the
/// cache compares straight against those bytes rather than copying them.
///
/// `T` is whatever a compiled pattern is to the caller: a [`Pattern`] where one
/// syllable is being matched, a `Vec<Elem>` where a sequence is.
struct PatternCache<T> {
    /// The text of the pattern the rest of this holds.
    key: Vec<u8>,
    /// Its compiled form, or `None` before anything has been compiled.
    compiled: Option<T>,
}

impl<T> PatternCache<T> {
    const fn new() -> Self {
        Self {
            key: Vec::new(),
            compiled: None,
        }
    }

    /// The compiled form of `text`, compiling it only if it is not the one
    /// already in hand.
    ///
    /// `compile` answers `None` for a pattern that names nothing legal, and that
    /// text comes back as the `Err` for the caller to report.
    #[inline]
    fn get<'a>(
        &'a mut self,
        text: &str,
        compile: impl Fn(&str) -> Option<T>,
    ) -> std::result::Result<&'a T, String> {
        // The `None` test is not redundant with the key comparison: an empty key
        // and an empty pattern are the same bytes, so the first row would
        // otherwise compare equal to a cache holding nothing.
        if self.compiled.is_none() || self.key.as_slice() != text.as_bytes() {
            match compile(text) {
                Some(compiled) => {
                    self.key.clear();
                    self.key.extend_from_slice(text.as_bytes());
                    self.compiled = Some(compiled);
                }
                None => return Err(text.to_owned()),
            }
        }
        Ok(self
            .compiled
            .as_ref()
            .expect("a pattern was compiled above"))
    }
}

/// [`pinyin::compile_pattern`] as the `Option` a [`PatternCache`] asks for.
///
/// A pattern that names nothing legal compiles to `Pattern::Never`, which is
/// this one spelling of failure restated as the one the cache checks for.
fn compile_one(text: &str) -> Option<Pattern> {
    match pinyin::compile_pattern(text) {
        Pattern::Never => None,
        pattern => Some(pattern),
    }
}

/// Report a pattern that names nothing legal.
///
/// Such a pattern is a typo far more often than it is an intent to match
/// nothing, so it is an error rather than a quiet `false` for every row — and
/// the message names the pattern, since the query that hit it may have had
/// millions of rows and only one of them wrong.
fn invalid_pattern(text: &str) -> Error {
    Error::invalid_input(format!("Invalid pinyin pattern: '{text}'"))
}

/// `pinyin_match(PINYIN, VARCHAR) -> BOOLEAN`, one syllable.
struct PinyinMatch;

impl ScalarCallbacks for PinyinMatch {
    type BindData = ();
    type InitData = ();

    fn exec(
        &self,
        _context: &Context,
        _bind_data: Option<&Self::BindData>,
        _init_data: Option<&mut Self::InitData>,
        vectors: &mut VectorCollection,
        output: Vector<'_, Unknown>,
    ) -> Result<()> {
        let syllables = vectors.get_vector_at::<u16>(0)?;
        let patterns = vectors.get_vector_at::<String>(1)?;
        let row_count = vectors.row_count()?;

        let mut output = output.cast::<bool>()?;
        output.set_size(row_count)?;
        let mut writer = output.writer()?;

        let syllable_reader = syllables.reader()?;
        let pattern_reader = patterns.reader()?;
        let mut cache = PatternCache::new();

        for row in 0..row_count {
            match (syllable_reader.get(row)?, pattern_reader.get(row)?) {
                (Some(value), Some(text)) => {
                    let compiled = cache
                        .get(text, compile_one)
                        .map_err(|text| invalid_pattern(&text))?;
                    writer.set(row, &compiled.matches(*value))?;
                }
                // A NULL syllable or pattern has no answer to give.
                _ => writer.set_null(row)?,
            }
        }
        Ok(())
    }
}

/// The `PINYIN[]` overload: match a whole list of syllables against a
/// whitespace-separated pattern.
struct PinyinMatchList;

impl ScalarCallbacks for PinyinMatchList {
    type BindData = ();
    type InitData = ();

    fn exec(
        &self,
        _context: &Context,
        _bind_data: Option<&Self::BindData>,
        _init_data: Option<&mut Self::InitData>,
        vectors: &mut VectorCollection,
        output: Vector<'_, Unknown>,
    ) -> Result<()> {
        let lists = vectors.get_vector_at::<List<u16>>(0)?;
        let patterns = vectors.get_vector_at::<String>(1)?;
        let row_count = vectors.row_count()?;

        let mut output = output.cast::<bool>()?;
        output.set_size(row_count)?;
        let mut writer = output.writer()?;

        let list_reader = lists.row_reader()?;
        let pattern_reader = patterns.reader()?;
        let mut cache: PatternCache<Vec<pinyin::Elem>> = PatternCache::new();

        // Only a null-free row stages its syllables here; a row with a NULL
        // element needs no copy at all. Reused across rows either way.
        let mut syllables: Vec<u16> = Vec::new();

        for row in 0..row_count {
            // A NULL pattern names nothing; a NULL list has no syllables.
            let (Some(elements), Some(text)) = (list_reader.get(row)?, pattern_reader.get(row)?)
            else {
                writer.set_null(row)?;
                continue;
            };

            let compiled = cache
                .get(text, pinyin::compile_sequence)
                .map_err(|text| invalid_pattern(&text))?;

            // A null anywhere in the list makes the whole answer null: there is
            // no syllable there to have matched or not matched.
            syllables.clear();
            let mut null_element = false;
            for element in elements.iter() {
                match element {
                    Some(value) => syllables.push(*value),
                    None => {
                        null_element = true;
                        break;
                    }
                }
            }

            if null_element {
                writer.set_null(row)?;
            } else {
                writer.set(row, &pinyin::match_sequence(compiled, &syllables))?;
            }
        }
        Ok(())
    }
}

/// `pinyin_pattern(VARCHAR) -> STRUCT(mask USMALLINT, value USMALLINT)`, the
/// compiled form of a pattern.
///
/// A pattern is one masked compare, and this hands back its two halves rather
/// than performing it, so that the compare can be left to DuckDB. That is the
/// whole point: the argument here is a literal, so the call contains no column,
/// DuckDB's constant folding evaluates it once at optimize time and drops it,
/// and what is left is `(s & mask) = value` — ordinary bitwise SQL on the
/// packed syllable, which the engine can run over the column itself.
///
/// ```sql
/// SELECT * FROM t WHERE (s & pinyin_pattern('?ang').mask)
///                     = pinyin_pattern('?ang').value;
/// ```
///
/// The pattern appears twice there and is still evaluated once. `pinyin_match`
/// cannot be folded this way — its first argument is the column, so the call
/// can never leave the per-row path — which is what makes it several times
/// slower over a large scan even though the work per row is the same compare.
///
/// Unlike `pinyin_match`, which answers `false` for a list with no syllable at
/// the position asked about, the bitwise form of an expression like
/// `(p[1] & mask) = value` answers `NULL` for one. Both filter the row out, so
/// the difference only shows if the result is projected rather than filtered.
struct PinyinPattern;

impl ScalarCallbacks for PinyinPattern {
    type BindData = ();
    type InitData = ();

    fn exec(
        &self,
        _context: &Context,
        _bind_data: Option<&Self::BindData>,
        _init_data: Option<&mut Self::InitData>,
        vectors: &mut VectorCollection,
        output: Vector<'_, Unknown>,
    ) -> Result<()> {
        let patterns = vectors.get_vector_at::<String>(0)?;
        let row_count = vectors.row_count()?;

        let mut output = output.cast::<PatternParts>()?;
        output.set_size(row_count)?;
        let mut writer = output.row_writer()?;

        let pattern_reader = patterns.reader()?;
        // The same cache the overloads use, though here it rarely earns
        // anything: a repeated literal is a constant, and a constant folds, so
        // the per-row path this is on is the fallback of a pattern that comes
        // from a column.
        let mut cache = PatternCache::new();

        for row in 0..row_count {
            let Some(text) = pattern_reader.get(row)? else {
                // No pattern, so nothing to compile and no answer to give.
                writer.set_null(row)?;
                continue;
            };

            let compiled = cache
                .get(text, compile_one)
                .map_err(|text| invalid_pattern(&text))?;

            if let Pattern::Mask { mask, expect } = *compiled {
                writer.set(
                    row,
                    &PatternParts {
                        mask,
                        value: expect,
                    },
                )?;
            }
        }
        Ok(())
    }
}
