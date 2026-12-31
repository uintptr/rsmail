//! Full-text search over every stored message.
//!
//! The index is a tantivy index in a directory next to the database. SQLite stays the
//! source of truth: triggers queue every message whose searchable text or folders change
//! (`search_queue`), and an indexer thread brings the index up to date a moment later. The
//! index holds no text of its own, only what finding messages needs, so it can be deleted
//! at any time: it is rebuilt from SQLite at the next start, in seconds.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Context;
use rusqlite::{Connection, OptionalExtension, params};
use tantivy::collector::{Count, TopDocs};
use tantivy::columnar::Column;
use tantivy::query::{
    BooleanQuery, BoostQuery, FuzzyTermQuery, Occur, Query, TermQuery, TermSetQuery,
};
use tantivy::schema::{
    FAST, Field, INDEXED, IndexRecordOption, Schema, TextFieldIndexing, TextOptions,
};
use tantivy::tokenizer::{
    AsciiFoldingFilter, LowerCaser, RemoveLongFilter, SimpleTokenizer, TextAnalyzer,
};
use tantivy::{
    DocAddress, Index, IndexReader, IndexWriter, Order, ReloadPolicy, Searcher, TantivyDocument,
    Term,
};

use crate::db::{FolderId, MessageId, UserId};
use crate::events::Event;
use crate::services::Services;

/// Bumped whenever the schema or the tokenizer changes: an index of another version is
/// deleted and rebuilt at startup.
const INDEX_VERSION: &str = "2";
/// Written next to tantivy's files, holding [`INDEX_VERSION`].
const VERSION_FILE: &str = "rsmail-index-version";
/// Name the tokenizer below is registered under.
const TOKENIZER: &str = "mail";
/// Longest token kept, in bytes. Longer ones are base64, URLs and other noise.
const MAX_TOKEN_BYTES: usize = 40;
/// Most of a body, or of a message's attachments' text, that is indexed, in bytes; past
/// this it is rarely what people look for.
const MAX_BODY_BYTES: usize = 1 << 20;

/// Queue rows handled per commit.
const BATCH: i64 = 2000;
/// How often an idle indexer looks for queued messages. New mail is searchable this long
/// after it is stored, at most.
const POLL: Duration = Duration::from_millis(250);
/// Pause after a failed pass (say, a full disk) before trying again.
const RETRY: Duration = Duration::from_secs(30);
/// Memory the index writer may use before it writes a segment. 15 MB is tantivy's least.
const WRITER_MEMORY: usize = 32_000_000;
/// A rebuild or a large sync is logged once the indexer has caught up, past this many
/// queued changes.
const LOG_BACKLOG: usize = 5000;
/// A backlog that lasts this long shows in its users' status bars: the short ones of new
/// mail would only flicker there.
const SHOW_AFTER: Duration = Duration::from_secs(1);
/// How often the size of a backlog that shows is sent again, for tabs opened meanwhile.
/// Counting 200,000 queued messages takes about 130 ms, so not much more often.
const REPORT_EVERY: Duration = Duration::from_secs(2);

/// Messages per page of results, newest first.
pub const PAGE_SIZE: usize = 50;
/// How many best matches lead the first page.
const TOP_HITS: usize = 3;
/// Best-scoring candidates the top hits are picked from once recency counts.
const TOP_CANDIDATES: usize = 20;
/// Top hits show only when there are this many results; with fewer, the list is short
/// enough to read whole.
const TOP_HITS_FROM: usize = 8;
/// Words of a search used; the rest are ignored.
const MAX_WORDS: usize = 8;
/// Shortest word that matches words one typo away, when nothing matches as typed (shorter
/// ones would match far too many words).
const FUZZY_FROM: usize = 4;

/// The searched fields, in the order of [`Fields::text`], and how much a match in each
/// counts.
const FIELD_WEIGHTS: [(&str, f32); 6] = [
    ("subject", 3.0),
    ("sender", 3.0),
    ("files", 2.0),
    ("recipients", 1.5),
    ("body", 1.0),
    // The text inside attachments (extract.rs).
    ("attached", 1.0),
];

/// Lowercases, folds accents ("é" to "e") and splits on anything that is not a letter or a
/// digit, so "Maya@Example.net" is "maya", "example", "net".
fn analyzer() -> TextAnalyzer {
    TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(RemoveLongFilter::limit(MAX_TOKEN_BYTES))
        .filter(LowerCaser)
        .filter(AsciiFoldingFilter)
        .build()
}

/// Handles on the schema's fields.
#[derive(Debug, Clone, Copy)]
struct Fields {
    /// The message's row id: finds its entry again to replace or delete it.
    id: Field,
    /// Every folder holding the message: a search covers some folders.
    folders: Field,
    /// Sorts results newest first.
    date: Field,
    /// The searched text, in [`FIELD_WEIGHTS`] order.
    text: [Field; 6],
}

fn schema() -> (Schema, Fields) {
    let mut builder = Schema::builder();
    // Only word frequencies, no positions: there are no phrase searches, and positions
    // would make the index much bigger.
    let text = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer(TOKENIZER)
            .set_index_option(IndexRecordOption::WithFreqs),
    );
    let id = builder.add_i64_field("id", INDEXED | FAST);
    let folders = builder.add_i64_field("folders", INDEXED);
    let date = builder.add_i64_field("date", FAST);
    // `map` on an array gives an array of the same length, so `text` lines up with
    // FIELD_WEIGHTS by construction.
    let text = FIELD_WEIGHTS.map(|(name, _)| builder.add_text_field(name, text.clone()));
    let fields = Fields {
        id,
        folders,
        date,
        text,
    };
    (builder.build(), fields)
}

/// Whether [`SearchIndex::open`] found an index or made an empty one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opened {
    /// The index on disk was kept.
    Existing,
    /// There was none, or one of another version: it is empty, and every message must be
    /// queued ([`queue_all`]).
    Empty,
}

/// The search index, shared by request threads (which search) and the indexer thread
/// (which writes).
pub struct SearchIndex {
    index: Index,
    reader: IndexReader,
    fields: Fields,
}

impl SearchIndex {
    fn new(index: Index) -> tantivy::Result<Self> {
        index.tokenizers().register(TOKENIZER, analyzer());
        // Manual: the indexer reloads after each commit, so searches see a change as soon
        // as it is committed, and no thread has to watch the directory.
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        Ok(Self {
            index,
            reader,
            fields: schema().1,
        })
    }

    /// Opens the index in `dir`, or makes an empty one if there is none or it is of
    /// another version.
    ///
    /// # Arguments
    ///
    /// * `dir` - The index's directory, created if missing
    ///
    /// # Returns
    ///
    /// The index, and whether it is new and must be filled.
    ///
    /// # Errors
    ///
    /// Fails if the directory cannot be read or written, or holds files that are not a
    /// search index (rsmail never deletes those).
    pub fn open<P>(dir: P) -> anyhow::Result<(Self, Opened)>
    where
        P: AsRef<Path>,
    {
        let dir = dir.as_ref();
        let version = dir.join(VERSION_FILE);
        if fs::read_to_string(&version).is_ok_and(|found| found.trim() == INDEX_VERSION) {
            match Index::open_in_dir(dir).and_then(Self::new) {
                Ok(index) => return Ok((index, Opened::Existing)),
                Err(error) => tracing::warn!("rebuilding the search index: {error}"),
            }
        }
        if dir.exists() {
            let ours = version.exists() || dir.join("meta.json").exists();
            let empty = fs::read_dir(dir)?.next().is_none();
            anyhow::ensure!(
                ours || empty,
                "{} is not a search index; move it out of the way",
                dir.display()
            );
            fs::remove_dir_all(dir).with_context(|| format!("deleting {}", dir.display()))?;
        }
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let index = Index::create_in_dir(dir, schema().0)?;
        // No version file yet: [`mark_queued`] writes it once every message is queued.
        Ok((Self::new(index)?, Opened::Empty))
    }

    /// An empty index in memory, for tests.
    #[cfg(test)]
    pub fn in_memory() -> Self {
        Self::new(Index::create_in_ram(schema().0)).expect("in-memory index opens")
    }

    /// The index's writer. There can be only one at a time: the indexer thread's.
    ///
    /// # Errors
    ///
    /// Fails if another writer holds the index's lock.
    pub fn writer(&self) -> tantivy::Result<IndexWriter> {
        self.index.writer_with_num_threads(1, WRITER_MEMORY)
    }

    fn query(&self, search: &SearchText, folders: &[FolderId]) -> BooleanQuery {
        let last = search.words.len().saturating_sub(1);
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = search
            .words
            .iter()
            .enumerate()
            .map(|(index, word)| {
                let typing = search.typing && index == last;
                let options = FIELD_WEIGHTS
                    .iter()
                    .zip(self.fields.text)
                    .flat_map(|((_, weight), field)| {
                        word_queries(field, *weight, word, typing, search.typos)
                    })
                    .collect();
                // Every word must match, in one field or another.
                (
                    Occur::Must,
                    Box::new(BooleanQuery::new(options)) as Box<dyn Query>,
                )
            })
            .collect();
        let folders = folders
            .iter()
            .map(|folder| Term::from_field_i64(self.fields.folders, i64::from(*folder)));
        clauses.push((Occur::Must, Box::new(TermSetQuery::new(folders))));
        BooleanQuery::new(clauses)
    }

    /// Finds the messages of `folders` that match `search`.
    ///
    /// # Arguments
    ///
    /// * `search` - The words searched for
    /// * `folders` - Where to look; a message in any of them counts
    /// * `offset` - How many of the newest results to skip (paging)
    /// * `now` - The current Unix time, which recency is measured from
    ///
    /// # Returns
    ///
    /// The number of results, a page of them newest first and, on the first page of a
    /// long list, the best matches. When nothing matches as typed, words one typo away
    /// match: the results say so.
    ///
    /// # Errors
    ///
    /// Returns tantivy's error if the index cannot be read.
    pub fn search(
        &self,
        search: &SearchText,
        folders: &[FolderId],
        offset: usize,
        now: i64,
    ) -> tantivy::Result<Hits> {
        let hits = self.search_as(search, folders, offset, now)?;
        let typos = search.with_typos();
        if hits.total > 0 || typos == *search {
            return Ok(hits);
        }
        Ok(Hits {
            typos: true,
            ..self.search_as(&typos, folders, offset, now)?
        })
    }

    fn search_as(
        &self,
        search: &SearchText,
        folders: &[FolderId],
        offset: usize,
        now: i64,
    ) -> tantivy::Result<Hits> {
        if search.words.is_empty() || folders.is_empty() {
            return Ok(Hits::default());
        }
        let query = self.query(search, folders);
        let searcher = self.reader.searcher();
        let newest = TopDocs::with_limit(PAGE_SIZE)
            .and_offset(offset)
            .order_by_fast_field::<i64>("date", Order::Desc);
        let (total, newest) = searcher.search(&query, &(Count, newest))?;
        let newest: Vec<DocAddress> = newest.into_iter().map(|(_, address)| address).collect();
        let top = if offset == 0 && total >= TOP_HITS_FROM {
            let best = searcher.search(
                &query,
                &TopDocs::with_limit(TOP_CANDIDATES).order_by_score(),
            )?;
            top_hits(&searcher, &best, now)?
        } else {
            Vec::new()
        };
        Ok(Hits {
            total,
            top,
            newest: column_values(&searcher, &newest, "id")?,
            typos: false,
        })
    }

    /// Makes committed changes visible to searches.
    fn reload(&self) -> tantivy::Result<()> {
        self.reader.reload()
    }
}

/// How one word of a search can match one field: exactly (scored by how often the word is
/// in the field, and how rare it is elsewhere), as the start of a longer word while it is
/// being typed, or one typo away when `typos` allows it. The looser matches count less.
fn word_queries(
    field: Field,
    weight: f32,
    word: &str,
    typing: bool,
    typos: bool,
) -> Vec<(Occur, Box<dyn Query>)> {
    let term = Term::from_field_text(field, word);
    let boosted = |query: Box<dyn Query>, factor: f32| -> (Occur, Box<dyn Query>) {
        (
            Occur::Should,
            Box::new(BoostQuery::new(query, weight * factor)),
        )
    };
    let mut queries = vec![boosted(
        Box::new(TermQuery::new(term.clone(), IndexRecordOption::WithFreqs)),
        1.0,
    )];
    if typing {
        queries.push(boosted(
            Box::new(FuzzyTermQuery::new_prefix(term.clone(), 0, true)),
            0.8,
        ));
    }
    if typos && word.chars().count() >= FUZZY_FROM {
        let one_typo = if typing {
            FuzzyTermQuery::new_prefix(term, 1, true)
        } else {
            FuzzyTermQuery::new(term, 1, true)
        };
        queries.push(boosted(Box::new(one_typo), 0.4));
    }
    queries
}

/// Reads a fast field of each document, opening its column once per segment.
fn column_values(
    searcher: &Searcher,
    addresses: &[DocAddress],
    field: &str,
) -> tantivy::Result<Vec<i64>> {
    let mut columns: HashMap<u32, Column<i64>> = HashMap::new();
    let mut values = Vec::with_capacity(addresses.len());
    for address in addresses {
        let column = match columns.entry(address.segment_ord) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(
                searcher
                    .segment_reader(address.segment_ord)
                    .fast_fields()
                    .i64(field)?,
            ),
        };
        // Every entry has both fields, so a missing value cannot happen; 0 would only
        // point at no message.
        values.push(column.first(address.doc_id).unwrap_or_default());
    }
    Ok(values)
}

/// How much more a match counts for being recent: twice for today's mail, 1.5 times for
/// last month's, barely more for last year's.
fn recency(date: i64, now: i64) -> f32 {
    // A date in the future counts as today.
    let age = u64::try_from(now.saturating_sub(date)).unwrap_or(0);
    let days = Duration::from_secs(age).as_secs_f32() / 86_400.0;
    1.0 + 1.0 / (1.0 + days / 30.0)
}

/// The best matches once recency counts, best first.
fn top_hits(
    searcher: &Searcher,
    best: &[(f32, DocAddress)],
    now: i64,
) -> tantivy::Result<Vec<i64>> {
    let addresses: Vec<DocAddress> = best.iter().map(|(_, address)| *address).collect();
    let ids = column_values(searcher, &addresses, "id")?;
    let dates = column_values(searcher, &addresses, "date")?;
    let mut ranked: Vec<(f32, i64)> = best
        .iter()
        .zip(ids.iter().zip(&dates))
        .map(|((score, _), (id, date))| (score * recency(*date, now), *id))
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
    Ok(ranked
        .into_iter()
        .take(TOP_HITS)
        .map(|(_, id)| id)
        .collect())
}

/// What [`SearchIndex::search`] found. Messages are row ids as the index holds them, not
/// `MessageId`s: those only come from the database, which is asked for the rows next (and
/// skips any message deleted since it was indexed).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hits {
    /// How many messages match.
    pub total: usize,
    /// The best matches, on the first page of a long enough list. They are among the
    /// newest too, on this page or a later one.
    pub top: Vec<i64>,
    /// A page of the matches, newest first.
    pub newest: Vec<i64>,
    /// Nothing matched as typed: these match words one typo away. Highlight them with
    /// [`SearchText::with_typos`].
    pub typos: bool,
}

/// The words of a search, spelled as the index spells them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchText {
    words: Vec<String>,
    /// Whether the last word is still being typed (no space after it), so that it also
    /// matches longer words.
    typing: bool,
    /// Whether words of [`FUZZY_FROM`] letters or more also match words one typo away.
    typos: bool,
}

impl SearchText {
    /// Splits what the user typed into words, lowercased and without accents.
    ///
    /// # Arguments
    ///
    /// * `input` - The search box's text; words past the eighth are ignored
    pub fn parse<S>(input: S) -> Self
    where
        S: AsRef<str>,
    {
        let input = input.as_ref();
        let mut analyzer = analyzer();
        let mut stream = analyzer.token_stream(input);
        let mut words = Vec::new();
        while words.len() < MAX_WORDS && stream.advance() {
            words.push(stream.token().text.clone());
        }
        Self {
            words,
            typing: !input.ends_with(char::is_whitespace),
            typos: false,
        }
    }

    /// The same words, also matching words one typo away; unchanged if no word is long
    /// enough for that.
    pub fn with_typos(&self) -> Self {
        Self {
            typos: self
                .words
                .iter()
                .any(|word| word.chars().count() >= FUZZY_FROM),
            ..self.clone()
        }
    }

    /// Whether a word of some text (spelled as the index spells it) matches the search,
    /// the way the index matches it.
    fn matches(&self, token: &str) -> bool {
        let last = self.words.len().saturating_sub(1);
        self.words.iter().enumerate().any(|(index, word)| {
            let typing = self.typing && index == last;
            let fuzzy = self.typos && word.chars().count() >= FUZZY_FROM;
            token == word
                || (typing && token.starts_with(word.as_str()))
                || (fuzzy && typing && prefix_within_one_edit(token, word))
                || (fuzzy && !typing && within_one_edit(token, word))
        })
    }
}

/// Whether `a` becomes `b` with at most one edit: a letter added, removed or replaced, or
/// two neighbours swapped (tantivy's fuzzy distance 1, with transpositions).
fn within_one_edit(a: &str, b: &str) -> bool {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let common = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    // `get(n..)` is the slice from n on; it is `None` only past the end, which cannot be
    // since `common` is at most the shorter length.
    let (a, b) = (
        a.get(common..).unwrap_or_default(),
        b.get(common..).unwrap_or_default(),
    );
    let after = |slice: &[char], n: usize| slice.get(n..).unwrap_or_default().to_vec();
    match (a.len(), b.len()) {
        (0 | 1, 0) | (0, 1) => true,
        (left, right) if left == right => {
            let replaced = after(a, 1) == after(b, 1);
            let swapped = left >= 2
                && a.first() == b.get(1)
                && a.get(1) == b.first()
                && after(a, 2) == after(b, 2);
            replaced || swapped
        }
        (left, right) if left.saturating_sub(right) == 1 => after(a, 1) == b,
        (left, right) if right.saturating_sub(left) == 1 => a == after(b, 1),
        _ => false,
    }
}

/// Whether some start of `token` is within one edit of `word`: how a fuzzy prefix search
/// matches while the word is being typed.
fn prefix_within_one_edit(token: &str, word: &str) -> bool {
    let length = word.chars().count();
    let token_length = token.chars().count();
    (length.saturating_sub(1)..=length.saturating_add(1))
        .filter(|count| *count <= token_length)
        .any(|count| {
            let end = token
                .char_indices()
                .nth(count)
                .map_or(token.len(), |(index, _)| index);
            within_one_edit(&token[..end], word)
        })
}

/// Splits `text` around the words that match `search`.
///
/// # Returns
///
/// The text in parts that alternate between plain and matched, starting with plain (which
/// may be empty), so the page can mark every second part without parsing any HTML.
pub fn highlight(text: &str, search: &SearchText) -> Vec<String> {
    let mut analyzer = analyzer();
    let mut stream = analyzer.token_stream(text);
    let mut parts = Vec::new();
    let mut plain_from = 0;
    while stream.advance() {
        let token = stream.token();
        if search.matches(&token.text) {
            // Token offsets are byte positions in `text`, on character boundaries.
            parts.push(text[plain_from..token.offset_from].to_owned());
            parts.push(text[token.offset_from..token.offset_to].to_owned());
            plain_from = token.offset_to;
        }
    }
    parts.push(text[plain_from..].to_owned());
    parts
}

/// Characters of a body shown around its first match.
const EXCERPT_CHARS: usize = 180;
/// Of those, about how many come before the match.
const EXCERPT_LEAD: usize = 40;
/// Most of a body looked through for a match, in bytes.
const EXCERPT_SCAN_BYTES: usize = 64 * 1024;

/// The part of a body around its first word that matches `search`, highlighted.
///
/// # Returns
///
/// Parts as [`highlight`] returns them, or `None` if no word of the body's start matches.
pub fn excerpt(body: &str, search: &SearchText) -> Option<Vec<String>> {
    let scanned = &body[..body.floor_char_boundary(EXCERPT_SCAN_BYTES)];
    let mut analyzer = analyzer();
    let mut stream = analyzer.token_stream(scanned);
    let mut first = None;
    while first.is_none() && stream.advance() {
        if search.matches(&stream.token().text) {
            first = Some(stream.token().offset_from);
        }
    }
    let first = first?;
    // Back up a few words for context: to the first space at least EXCERPT_LEAD
    // characters before the match, or to the start.
    let start = scanned[..first]
        .char_indices()
        .rev()
        .nth(EXCERPT_LEAD)
        .and_then(|(lead, _)| {
            scanned[lead..first]
                .find(char::is_whitespace)
                .map(|space| lead.saturating_add(space))
        })
        .unwrap_or(0);
    let mut text = String::with_capacity(EXCERPT_CHARS + 3);
    if start > 0 {
        text.push_str("...");
    }
    // Line breaks and runs of spaces become single spaces: the excerpt is one line.
    for (index, word) in scanned[start..].split_whitespace().enumerate() {
        if index > 0 {
            text.push(' ');
        }
        text.push_str(word);
        if text.chars().count() >= EXCERPT_CHARS {
            break;
        }
    }
    Some(highlight(&text, search))
}

/// Builds a message's index entry from SQLite.
///
/// # Returns
///
/// `None` if the message is gone, or in no folder (it was moved and the destination has
/// not been synced yet): it should not be found.
fn document(
    conn: &Connection,
    fields: Fields,
    id: MessageId,
) -> rusqlite::Result<Option<TantivyDocument>> {
    let folders: Vec<i64> = conn
        .prepare_cached("SELECT folder_id FROM folder_messages WHERE message_id = ?1")?
        .query_map([id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    if folders.is_empty() {
        return Ok(None);
    }
    let found = conn
        .prepare_cached(
            "SELECT date, subject, from_name || ' ' || from_addr, \
             to_addrs || ' ' || cc_addrs, coalesce(text_body, '') FROM messages WHERE id = ?1",
        )?
        .query_row([id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .optional()?;
    let Some((date, subject, sender, recipients, body)) = found else {
        return Ok(None);
    };
    let files: Vec<String> = conn
        .prepare_cached(
            "SELECT filename FROM attachments \
             WHERE message_id = ?1 AND inline = 0 AND filename IS NOT NULL",
        )?
        .query_map([id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let attached: Vec<String> = conn
        .prepare_cached(
            "SELECT text FROM attachments WHERE message_id = ?1 AND text IS NOT NULL \
             ORDER BY section",
        )?
        .query_map([id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let attached = attached.join("\n");

    let mut document = TantivyDocument::new();
    document.add_i64(fields.id, i64::from(id));
    document.add_i64(fields.date, date);
    for folder in folders {
        document.add_i64(fields.folders, folder);
    }
    // Same order as FIELD_WEIGHTS, and so as `fields.text`.
    let texts = [
        subject.as_str(),
        sender.as_str(),
        &files.join(" "),
        recipients.as_str(),
        &body[..body.floor_char_boundary(MAX_BODY_BYTES)],
        &attached[..attached.floor_char_boundary(MAX_BODY_BYTES)],
    ];
    for (field, text) in fields.text.into_iter().zip(texts) {
        document.add_text(field, text);
    }
    Ok(Some(document))
}

/// Brings the index entries of queued messages up to date: one batch, in one commit.
///
/// # Arguments
///
/// * `services` - The database and the index
/// * `writer` - The index's writer
///
/// # Returns
///
/// How many queue rows were handled; 0 when the queue was empty.
///
/// # Errors
///
/// Fails if the database cannot be read or the index written; the rows stay queued.
pub fn index_pending(services: &Services, writer: &mut IndexWriter) -> anyhow::Result<usize> {
    let conn = services.pool.get()?;
    let queued: Vec<(i64, MessageId)> = conn
        .prepare_cached("SELECT seq, message_id FROM search_queue ORDER BY seq LIMIT ?1")?
        .query_map([BATCH], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let Some(&(last, _)) = queued.last() else {
        return Ok(0);
    };
    let fields = services.search.fields;
    // A message is often queued several times (stored, then linked to a folder): once is
    // enough.
    let ids: HashSet<MessageId> = queued.iter().map(|(_, id)| *id).collect();
    for id in ids {
        // Deleting first and adding after replaces the entry: a delete only removes what
        // was added before it.
        writer.delete_term(Term::from_field_i64(fields.id, i64::from(id)));
        if let Some(document) = document(&conn, fields, id)? {
            writer.add_document(document)?;
        }
    }
    writer.commit()?;
    services.search.reload()?;
    // Only up to the last row read: rows queued meanwhile wait for the next batch.
    conn.execute("DELETE FROM search_queue WHERE seq <= ?1", params![last])?;
    Ok(queued.len())
}

/// Queues every stored message, to fill an empty index. What was queued before is
/// replaced, so each message is queued once.
///
/// # Returns
///
/// How many messages were queued.
///
/// # Errors
///
/// Returns the database error; nothing changes then.
pub fn queue_all(conn: &Connection) -> rusqlite::Result<usize> {
    // `unchecked_transaction` works on a shared `&Connection`; it is safe here because
    // nothing else uses this connection meanwhile. Dropped without `commit`, it rolls back.
    let transaction = conn.unchecked_transaction()?;
    transaction.execute("DELETE FROM search_queue", [])?;
    let queued = transaction.execute(
        "INSERT INTO search_queue (message_id) SELECT id FROM messages",
        [],
    )?;
    transaction.commit()?;
    Ok(queued)
}

/// Marks the new index in `dir` as this version's, once every message is queued for it
/// ([`queue_all`]). Until then the next start makes it again: a start stopped between
/// making the index and queueing would otherwise leave one that misses mail for good.
///
/// # Errors
///
/// Fails if the version file cannot be written.
pub fn mark_queued<P>(dir: P) -> anyhow::Result<()>
where
    P: AsRef<Path>,
{
    let version = dir.as_ref().join(VERSION_FILE);
    fs::write(&version, INDEX_VERSION).with_context(|| format!("writing {}", version.display()))
}

/// Tells each user how many of their messages wait for the index, and users told before
/// whose messages no longer wait that none do.
///
/// # Arguments
///
/// * `services` - The database, and the bus the events go out on
/// * `told` - The users told of a backlog last time; replaced by the users told now
///
/// # Errors
///
/// Returns the database error; nothing is sent then.
fn report_backlog(services: &Services, told: &mut HashSet<UserId>) -> anyhow::Result<()> {
    let waiting: Vec<(UserId, i64)> = services
        .pool
        .get()?
        .prepare_cached(
            "SELECT a.user_id, count(DISTINCT q.message_id) FROM search_queue q \
             JOIN messages m ON m.id = q.message_id JOIN accounts a ON a.id = m.account_id \
             GROUP BY a.user_id",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let users: HashSet<UserId> = waiting.iter().map(|(user, _)| *user).collect();
    for (user, messages) in waiting {
        let messages = usize::try_from(messages).unwrap_or_default();
        services.events.publish(user, &Event::Indexing { messages });
    }
    for user in told.difference(&users) {
        services
            .events
            .publish(*user, &Event::Indexing { messages: 0 });
    }
    *told = users;
    Ok(())
}

/// Starts the indexer thread, which keeps the index up to date for as long as rsmail runs.
///
/// # Errors
///
/// Fails if the index's writer cannot be had (another process holds it), or the thread
/// cannot start.
pub fn spawn_indexer(services: Arc<Services>) -> anyhow::Result<()> {
    let mut writer = services
        .search
        .writer()
        .context("opening the search index for writing")?;
    thread::Builder::new()
        .name("search-indexer".to_owned())
        .spawn(move || {
            // Queued changes handled since the queue was last empty, and since when.
            let mut backlog = 0;
            let mut since = Instant::now();
            // The users whose status bars show the backlog, and when they were last told.
            let mut told = HashSet::new();
            let mut reported: Option<Instant> = None;
            loop {
                match index_pending(&services, &mut writer) {
                    Ok(0) => {
                        if backlog >= LOG_BACKLOG {
                            tracing::info!(
                                changes = backlog,
                                seconds = since.elapsed().as_secs(),
                                "search index up to date"
                            );
                        }
                        backlog = 0;
                        reported = None;
                        // `drain` empties the set, so the next backlog starts from nobody.
                        for user in told.drain() {
                            services
                                .events
                                .publish(user, &Event::Indexing { messages: 0 });
                        }
                        thread::sleep(POLL);
                    }
                    Ok(handled) => {
                        if backlog == 0 {
                            since = Instant::now();
                        }
                        backlog = backlog.saturating_add(handled);
                        if since.elapsed() >= SHOW_AFTER
                            && reported.is_none_or(|at| at.elapsed() >= REPORT_EVERY)
                        {
                            reported = Some(Instant::now());
                            if let Err(error) = report_backlog(&services, &mut told) {
                                tracing::warn!("could not count the search backlog: {error:#}");
                            }
                        }
                    }
                    Err(error) => {
                        tracing::error!("search indexing failed: {error:#}");
                        thread::sleep(RETRY);
                    }
                }
            }
        })
        .context("starting the search indexer")?;
    Ok(())
}

/// Indexes everything queued, at once, for tests.
#[cfg(test)]
pub fn index_now(services: &Services) {
    let mut writer = services.search.writer().expect("writer");
    while index_pending(services, &mut writer).expect("indexed") > 0 {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{AccountId, UserId};
    use crate::jobs::tests::services;
    use crate::mailbox::{self, FolderPlan, NewAttachment, NewMessage};
    use crate::remote::{Flags, Role};

    const NOW: i64 = 1_800_000_000;
    const DAY: i64 = 86_400;

    /// An account with an inbox, an archive and a trash, in test services.
    struct Mailbox {
        services: Arc<Services>,
        account: AccountId,
        inbox: FolderId,
        archive: FolderId,
        trash: FolderId,
    }

    fn mailbox() -> Mailbox {
        let services = services();
        let conn = services.pool.get().expect("connection");
        let user: UserId = conn
            .query_row(
                "INSERT INTO users (username) VALUES ('joe') RETURNING id",
                [],
                |row| row.get(0),
            )
            .expect("user");
        let account: AccountId = conn
            .query_row(
                "INSERT INTO accounts (user_id, label, email, login, password_enc, imap_host, \
                 imap_port, smtp_host, smtp_port) \
                 VALUES (?1, 'joe', 'joe@example.com', 'joe', X'', 'imap', 993, 'smtp', 465) \
                 RETURNING id",
                [user],
                |row| row.get(0),
            )
            .expect("account");
        let plans: Vec<FolderPlan> = [
            ("INBOX", Role::Inbox),
            ("Archive", Role::Archive),
            ("Trash", Role::Trash),
        ]
        .into_iter()
        .enumerate()
        .map(|(position, (name, role))| FolderPlan {
            name: name.to_owned(),
            display_name: name.to_owned(),
            depth: 0,
            position: u32::try_from(position).expect("small"),
            role: Some(role),
            within: None,
        })
        .collect();
        let folders = mailbox::reconcile_folders(&conn, account, &plans).expect("folders");
        let ids: Vec<FolderId> = folders.iter().map(|folder| folder.id).collect();
        drop(conn);
        Mailbox {
            services,
            account,
            inbox: ids[0],
            archive: ids[1],
            trash: ids[2],
        }
    }

    fn message(subject: &str, body: &str, date: i64) -> NewMessage {
        NewMessage {
            date,
            subject: subject.to_owned(),
            from_name: "Sam Lee".to_owned(),
            from_addr: "sam@example.org".to_owned(),
            text_body: Some(body.to_owned()),
            ..NewMessage::default()
        }
    }

    impl Mailbox {
        fn add(&self, folder: FolderId, message: &NewMessage) -> MessageId {
            let id = {
                // The test pool has one connection: it must be back before `link`.
                let conn = self.services.pool.get().expect("connection");
                mailbox::insert_message(&conn, self.account, message).expect("inserted")
            };
            self.link(folder, id, message.date);
            id
        }

        fn link(&self, folder: FolderId, id: MessageId, date: i64) {
            let conn = self.services.pool.get().expect("connection");
            let uid: u32 = conn
                .query_row(
                    "SELECT coalesce(max(uid), 0) + 1 FROM folder_messages WHERE folder_id = ?1",
                    [folder],
                    |row| row.get(0),
                )
                .expect("next uid");
            mailbox::link(&conn, folder, uid, id, date, Flags::default()).expect("linked");
        }

        fn sql(&self, sql: &str, id: MessageId) {
            let conn = self.services.pool.get().expect("connection");
            conn.execute(sql, [id]).expect("statement runs");
        }

        fn queued(&self) -> u32 {
            let conn = self.services.pool.get().expect("connection");
            conn.query_row("SELECT count(*) FROM search_queue", [], |row| row.get(0))
                .expect("count")
        }

        fn search(&self, text: &str, folders: &[FolderId]) -> Hits {
            self.services
                .search
                .search(&SearchText::parse(text), folders, 0, NOW)
                .expect("searched")
        }

        /// The newest matches in the inbox and the archive.
        fn find(&self, text: &str) -> Vec<i64> {
            self.search(text, &[self.inbox, self.archive]).newest
        }
    }

    fn ids(messages: &[MessageId]) -> Vec<i64> {
        messages.iter().map(|id| i64::from(*id)).collect()
    }

    #[test]
    fn a_backlog_is_reported_to_its_user_and_so_is_its_end() {
        let mailbox = mailbox();
        let services = &mailbox.services;
        let user: UserId = services
            .pool
            .get()
            .expect("connection")
            .query_row(
                "SELECT user_id FROM accounts WHERE id = ?1",
                [mailbox.account],
                |row| row.get(0),
            )
            .expect("the owner");
        let tab = services.events.subscribe(user);
        // Each is queued twice, stored then linked, and counts once.
        mailbox.add(mailbox.inbox, &message("Quarterly report", "Figures", NOW));
        mailbox.add(mailbox.archive, &message("Lunch", "Noon?", NOW - DAY));
        let mut told = HashSet::new();

        report_backlog(services, &mut told).expect("reported");
        index_now(services);
        report_backlog(services, &mut told).expect("reported");

        let sent: Vec<String> = tab.try_iter().map(|json| json.to_string()).collect();
        assert_eq!(
            sent,
            [
                r#"{"type":"indexing","messages":2}"#,
                r#"{"type":"indexing","messages":0}"#
            ]
        );
        assert!(told.is_empty(), "nobody is waiting");
    }

    #[test]
    fn queueing_every_message_queues_each_once() {
        let mailbox = mailbox();
        mailbox.add(mailbox.inbox, &message("One", "", NOW));
        mailbox.add(mailbox.inbox, &message("Two", "", NOW));
        let before = mailbox.queued();

        let queued = queue_all(&mailbox.services.pool.get().expect("connection")).expect("queued");

        assert_eq!(before, 4, "each stored, then linked");
        assert_eq!((queued, mailbox.queued()), (2, 2));
    }

    #[test]
    fn words_are_lowercased_folded_and_capped() {
        let typed = SearchText::parse("Café  RÉSUMÉ maya@Example.net");
        let done = SearchText::parse("invoice ");
        let long = SearchText::parse("a b c d e f g h i j");

        assert_eq!(typed.words, ["cafe", "resume", "maya", "example", "net"]);
        assert!(typed.typing);
        assert!(!done.typing);
        assert_eq!(long.words.len(), MAX_WORDS);
    }

    #[test]
    fn one_edit_covers_a_typo_and_no_more() {
        for (a, b) in [
            ("elevation", "elevation"),
            ("elevatino", "elevation"),
            ("elevaton", "elevation"),
            ("elevationn", "elevation"),
            ("elevbtion", "elevation"),
        ] {
            assert!(within_one_edit(a, b), "{a} {b}");
        }
        for (a, b) in [
            ("elveatino", "elevation"),
            ("cat", "dog"),
            ("elevation", "elev"),
        ] {
            assert!(!within_one_edit(a, b), "{a} {b}");
        }
        assert!(prefix_within_one_edit("elevation", "elevta"));
        assert!(!prefix_within_one_edit("elevation", "xyzta"));
    }

    #[test]
    fn highlights_split_text_around_matched_words() {
        let search = SearchText::parse("invoice mar");

        let parts = highlight("Your Invoice for March, invoices due", &search);
        let typos = highlight("Your Invoice for March, invoices due", &search.with_typos());
        let accented = highlight("Résumé attached", &SearchText::parse("resume"));
        let none = highlight("Lunch", &search);

        assert_eq!(
            parts,
            ["Your ", "Invoice", " for ", "March", ", invoices due"]
        );
        assert_eq!(
            typos,
            [
                "Your ", "Invoice", " for ", "March", ", ", "invoices", " due"
            ]
        );
        assert_eq!(accented, ["", "Résumé", " attached"]);
        assert_eq!(none, ["Lunch"]);
    }

    #[test]
    fn an_excerpt_shows_the_words_around_the_first_match_on_one_line() {
        let filler = "word ".repeat(40);
        let body = format!("Hello Maya,\n\n{filler}the elevation\nof the site is 300 m.\nBye");
        let search = SearchText::parse("elevation ");

        let parts = excerpt(&body, &search).expect("matched");
        let start = excerpt("The elevation is fine", &search).expect("matched");

        assert!(parts[0].starts_with("...word"), "{parts:?}");
        assert_eq!(parts[1], "elevation");
        assert!(
            parts[2].starts_with(" of the site is 300 m. Bye"),
            "{parts:?}"
        );
        assert_eq!(start, ["The ", "elevation", " is fine"]);
        assert_eq!(excerpt("Nothing here", &search), None);
    }

    #[test]
    fn messages_are_found_by_any_field_while_typing_and_despite_typos() {
        let mail = mailbox();
        let invoice = mail.add(
            mail.inbox,
            &NewMessage {
                from_name: "Maya Chen".to_owned(),
                from_addr: "maya@example.net".to_owned(),
                attachments: vec![NewAttachment {
                    section: "2".to_owned(),
                    filename: Some("statement-march.pdf".to_owned()),
                    mime_type: "application/pdf".to_owned(),
                    size: 10,
                    content_id: None,
                    inline: false,
                }],
                ..message("Quarterly invoice", "Please find it attached.", NOW)
            },
        );
        let trail = mail.add(
            mail.archive,
            &NewMessage {
                to: "Robin <robin@example.com>".to_owned(),
                ..message("Lunch", "The elevation of the trail is 300 m.", NOW - DAY)
            },
        );
        let deleted = mail.add(mail.trash, &message("Invoice reminder", "", NOW));
        let court = mail.add(
            mail.inbox,
            &message("Court", "The trial starts Monday.", NOW - 2 * DAY),
        );

        index_now(&mail.services);

        assert_eq!(mail.find("invoice "), ids(&[invoice]));
        assert_eq!(mail.find("INVO"), ids(&[invoice]), "the start of a word");
        assert_eq!(mail.find("invoise "), ids(&[invoice]), "a typo");
        assert_eq!(mail.find("maya"), ids(&[invoice]), "the sender");
        assert_eq!(mail.find("statement"), ids(&[invoice]), "a file name");
        assert_eq!(mail.find("robin"), ids(&[trail]), "a recipient");
        assert_eq!(
            mail.find("elevaton "),
            ids(&[trail]),
            "the body, with a typo"
        );
        assert!(mail.search("elevaton ", &[mail.archive]).typos);
        assert_eq!(
            mail.find("trail "),
            ids(&[trail]),
            "typos only when nothing matches as typed"
        );
        assert!(!mail.search("trail ", &[mail.archive]).typos);
        assert_eq!(mail.find("trial "), ids(&[court]));
        assert_eq!(
            mail.find("example"),
            ids(&[invoice, trail, court]),
            "newest first"
        );
        assert_eq!(mail.find("quarterly invoice"), ids(&[invoice]));
        assert!(
            mail.find("invoice lunch ").is_empty(),
            "every word must match"
        );
        assert!(mail.find("in").contains(&i64::from(invoice)));
        assert_eq!(
            mail.search("invoice", &[mail.trash]).newest,
            ids(&[deleted]),
            "only the folders searched"
        );
        assert_eq!(mail.queued(), 0);
    }

    #[test]
    fn the_index_follows_moves_edits_and_deletions_but_not_flags() {
        let mail = mailbox();
        let id = mail.add(mail.inbox, &message("Budget", "", NOW));
        index_now(&mail.services);

        mail.sql(
            "UPDATE folder_messages SET flags = 3 WHERE message_id = ?1",
            id,
        );
        let queued_by_flags = mail.queued();
        mail.sql("DELETE FROM folder_messages WHERE message_id = ?1", id);
        mail.link(mail.archive, id, NOW);
        index_now(&mail.services);
        let in_inbox = mail.search("budget", &[mail.inbox]).total;
        let in_archive = mail.search("budget", &[mail.archive]).newest;

        mail.sql("UPDATE messages SET subject = 'Holidays' WHERE id = ?1", id);
        index_now(&mail.services);
        let renamed = (mail.find("budget").len(), mail.find("holidays"));

        mail.sql("DELETE FROM messages WHERE id = ?1", id);
        index_now(&mail.services);

        assert_eq!(queued_by_flags, 0);
        assert_eq!(in_inbox, 0);
        assert_eq!(in_archive, ids(&[id]));
        assert_eq!(renamed, (0, ids(&[id])));
        assert_eq!(mail.find("holidays").first(), None);
    }

    #[test]
    fn a_deleted_account_leaves_nothing_in_the_index() {
        let mail = mailbox();
        mail.add(mail.inbox, &message("Budget", "", NOW));
        index_now(&mail.services);

        mail.services
            .pool
            .get()
            .expect("connection")
            .execute("DELETE FROM accounts", [])
            .expect("deleted");
        let queued = mail.queued();
        index_now(&mail.services);

        assert!(queued > 0, "the cascade queues the account's messages");
        assert_eq!(mail.find("budget").first(), None);
    }

    #[test]
    fn results_come_newest_first_in_pages_and_a_long_list_starts_with_top_hits() {
        let mail = mailbox();
        let page_size = i64::try_from(PAGE_SIZE).expect("small");
        let newest: Vec<MessageId> = (0..=page_size)
            .map(|number| {
                let message = message("Weekly update", "The report is attached.", NOW - number);
                mail.add(mail.inbox, &message)
            })
            .collect();
        // Old, but its subject is the very word searched for.
        let best = mail.add(
            mail.archive,
            &message("Report", "The report, as promised.", NOW - 400 * DAY),
        );
        let few = mail.add(mail.inbox, &message("Minutes", "", NOW));
        index_now(&mail.services);
        let search = SearchText::parse("report ");
        let folders = [mail.inbox, mail.archive];

        let first = mail.services.search.search(&search, &folders, 0, NOW);
        let second = mail
            .services
            .search
            .search(&search, &folders, PAGE_SIZE, NOW);
        let short = mail.search("minutes", &folders);

        let first = first.expect("searched");
        let second = second.expect("searched");
        assert_eq!(first.total, newest.len() + 1);
        assert_eq!(first.newest, ids(&newest[..PAGE_SIZE]));
        assert_eq!(second.newest, ids(&[newest[PAGE_SIZE], best]));
        assert_eq!(first.top.len(), TOP_HITS);
        assert_eq!(first.top[0], i64::from(best));
        assert!(second.top.is_empty(), "only on the first page");
        assert_eq!(short.newest, ids(&[few]));
        assert!(short.top.is_empty(), "a short list has no top hits");
    }

    #[test]
    fn an_unqueued_index_or_one_of_another_version_is_rebuilt_and_other_files_are_left_alone() {
        let parent = tempfile::tempdir().expect("temporary directory");
        let dir = parent.path().join("search");
        let foreign = parent.path().join("notes");
        fs::create_dir(&foreign).expect("created");
        fs::write(foreign.join("todo.txt"), "keep").expect("written");

        let (_, created) = SearchIndex::open(&dir).expect("created");
        // Stopped before its messages were queued.
        let (_, remade) = SearchIndex::open(&dir).expect("made again");
        mark_queued(&dir).expect("marked");
        let (_, reopened) = SearchIndex::open(&dir).expect("reopened");
        fs::write(dir.join(VERSION_FILE), "0").expect("written");
        let (_, rebuilt) = SearchIndex::open(&dir).expect("rebuilt");
        let refused = SearchIndex::open(&foreign);

        assert_eq!(created, Opened::Empty);
        assert_eq!(remade, Opened::Empty);
        assert_eq!(reopened, Opened::Existing);
        assert_eq!(rebuilt, Opened::Empty);
        assert!(refused.is_err());
        assert!(foreign.join("todo.txt").exists());
    }
}
