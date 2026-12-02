//! Semantic recall for meetings: the dictation index, widened.
//!
//! The model, the similarity floor and the vector encoding all come from
//! `managers::history::semantic` — the same static embedding table, the same
//! measured floor, the same little-endian lanes. Nothing about the maths is
//! new here. What is new is the corpus: a meeting's summary and its transcript,
//! which FTS5 reaches only by literal word (and the summary not at all, because
//! generated notes were never written into `meeting_search_documents`).
//!
//! # Where the vectors live
//!
//! In the meeting database, beside the words they were derived from. Putting
//! them in `history.db` next to the dictation index would have been fewer
//! tables and one more copy of transcript text living outside the retention
//! sweep, the encryption key, and the cascade that deletes a meeting — a
//! meeting the user deleted would have kept its sentences in another file. The
//! model stays where it is; only the storage follows the corpus.
//!
//! # When they are built
//!
//! At artifact completion, by [`index_after_artifact`] — the moment the words a
//! reader will search for become final. Meetings that finished before this
//! index existed are picked up a couple at a time by [`top_up_index`] on
//! search, which terminates because every pass writes an index-state row, even
//! for a meeting with nothing embeddable in it. Correctness never depends on
//! the push: the state row records *what* was indexed, so a missed
//! notification costs latency, not accuracy.

use crate::audio_toolkit::spoken_edits::SENTENCE_END_MARKS;
use crate::managers::history::semantic::{
    cosine_of_vectors, cosine_similarity, encode_vector, SIMILARITY_FLOOR,
};
use crate::managers::history::{HistoryManager, SemanticQuery};
use crate::meeting::store::query_plane::MeetingQueryCandidate;
use crate::meeting::store::{MeetingStore, StoreError};
use crate::meeting::types::MeetingSessionId;
use indexmap::IndexSet;
use std::sync::Arc;
use tauri::{AppHandle, Manager};

/// Characters of transcript per chunk.
///
/// A static embedding mean-pools its tokens, so the unit matters twice over: a
/// whole meeting in one vector averages every subject into none of them, and a
/// single transcript segment is often five words of back-channel. A few
/// sentences is the granularity a person actually remembers and asks about.
const TARGET_CHUNK_CHARS: usize = 480;

// Include newly indexed meetings on the first page, without a whole-corpus rebuild.
const INDEX_TOP_UP_PER_SEARCH: usize = 2;

/// Index one session's text, replacing whatever was there.
/// A session that has been deleted is an ordinary no-op.
fn index_session(
    store: &MeetingStore,
    model_revision: &str,
    session_id: MeetingSessionId,
    embed: impl Fn(&str) -> Option<Vec<f32>>,
) -> Result<(), StoreError> {
    let Some(inputs) = store.semantic_index_inputs(session_id)? else {
        return Ok(());
    };
    // Keep first occurrence order for chunk ties. Identical text would embed
    // to the same score and snippet, and can never win as a second chunk.
    let texts: IndexSet<_> = inputs
        .summaries
        .into_iter()
        .chain(chunk_transcript(&inputs.transcript))
        .collect();
    let chunks: Vec<_> = texts
        .into_iter()
        .filter_map(|text| embed(&text).map(|vector| (text, encode_vector(&vector))))
        .collect();
    // Written even when `chunks` is empty. That row is what stops the backfill
    // from selecting a wordless meeting on every search for the rest of time.
    store.replace_semantic_chunks(session_id, &inputs.key, model_revision, utc_now_ms(), &chunks)
}

/// The artifact-completion hook.
///
/// Called with the store already in hand, on the processing job's own thread:
/// embedding a meeting is tokenize-and-look-up, not inference, and this is
/// already the background pass that just spent minutes transcribing. Failure is
/// logged and dropped — an unindexed meeting is still fully searchable by word,
/// and no receipt may wait on a cache.
pub fn index_after_artifact(
    app: Option<&AppHandle>,
    store: &MeetingStore,
    session_id: MeetingSessionId,
) {
    let Some(app) = app else {
        return;
    };
    let Some(history) = app.try_state::<Arc<HistoryManager>>() else {
        return;
    };
    // No fetch is started here. Whether this machine downloads the recall model
    // is dictation search's decision to make, and finishing a meeting is not
    // consent to a network round trip. `top_up_index` collects this session
    // once the model does arrive.
    let Some(model) = history.semantic_model() else {
        return;
    };
    if let Err(error) = index_session(store, model.revision(), session_id, |text| model.encode(text)) {
        log::warn!("Meeting semantic index skipped {session_id:?}: {error:?}");
    }
}

/// Backfill the newest stale meetings, best effort, before the first scan.
fn top_up_index(store: &MeetingStore, model_revision: &str, embed: impl Fn(&str) -> Option<Vec<f32>>) {
    let targets = match store.semantic_index_targets(model_revision, INDEX_TOP_UP_PER_SEARCH) {
        Ok(targets) => targets,
        Err(error) => {
            log::warn!("Meeting semantic backfill could not list targets: {error:?}");
            return;
        }
    };
    for session_id in targets {
        if let Err(error) = index_session(store, model_revision, session_id, &embed) {
            log::warn!("Meeting semantic backfill skipped {session_id:?}: {error:?}");
        }
    }
}

/// Meetings recalled by meaning rather than by word.
///
/// One row per meeting — its best-scoring chunk — so a meeting that circles a
/// subject for an hour does not crowd out every other answer. Rows below the
/// floor are not weak matches, they are absent: the floor is what keeps
/// "everything is a little bit similar to everything" out of a search box.
///
/// The chunk is what scores; the sentence inside it is what the reader is
/// shown. A chunk is a few sentences wide because that is the unit that embeds
/// to a subject, and quoting all of it hands an answering model 480 characters
/// of which one clause is the reason the row is there. So the winning chunk is
/// re-scored sentence by sentence, against the same query vector, and the
/// nearest sentence becomes the snippet.
///
/// A caller narrows only the snippets whose meeting survives lexical dedupe
/// and the audience's visibility filter.
pub(crate) fn meeting_matches(
    store: &MeetingStore,
    query: &SemanticQuery<'_>,
    before_utc_ms: Option<i64>,
    limit: usize,
) -> Result<Vec<MeetingQueryCandidate>, StoreError> {
    // Preserve progress even on queries that cannot embed: their pass can
    // prepare rows for the next search.
    top_up_index(store, query.model().revision(), |text| query.model().encode(text));
    let Some(vector) = query.vector() else {
        return Ok(Vec::new());
    };
    store.query_meetings_semantic(query.model().revision(), before_utc_ms, limit, |embedding| {
        cosine_similarity(embedding, vector).filter(|score| *score >= SIMILARITY_FLOOR)
    })
}

pub(super) fn narrow_snippet(candidate: &mut MeetingQueryCandidate, query: &SemanticQuery<'_>) {
    if let Some(sentence) = query.vector().and_then(|vector| {
        best_sentence(&candidate.snippet, vector, |text| query.model().encode(text))
    }) {
        candidate.snippet = sentence.to_owned();
    }
}

/// Consecutive transcript segments joined up to [`TARGET_CHUNK_CHARS`].
///
/// Segments are never split: a chunk overshoots rather than cutting a sentence
/// in half, because half a sentence embeds to half a meaning.
fn chunk_transcript(segments: &[String]) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_chars = 0;
    for segment in segments {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        if !current.is_empty() {
            if current_chars >= TARGET_CHUNK_CHARS {
                chunks.push(std::mem::take(&mut current));
                current_chars = 0;
            } else {
                current.push(' ');
                current_chars += 1;
            }
        }
        current.push_str(segment);
        current_chars += segment.chars().count();
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// The sentence of `chunk` nearest to `query`, or `None` when `chunk` is one
/// sentence and is therefore already the text that matched.
///
/// No floor applies here. The chunk cleared it, and this is not a second
/// membership decision: it picks which words of an answer that already belongs
/// on the page are the ones to show. A sentence the model cannot embed — no
/// token it knows — loses to any sentence it can, and a chunk of nothing but
/// such sentences keeps the chunk.
///
/// `embed` is the model the chunk was embedded with, taken as a function so
/// the choice can be tested against a vocabulary a test writes rather than a
/// 28.8MB download.
fn best_sentence<'chunk>(
    chunk: &'chunk str,
    query: &[f32],
    embed: impl Fn(&str) -> Option<Vec<f32>>,
) -> Option<&'chunk str> {
    let sentences = sentences(chunk);
    if sentences.len() < 2 {
        return None;
    }
    let mut best: Option<(f32, &str)> = None;
    for sentence in sentences {
        let Some(score) = embed(sentence)
            .as_deref()
            .and_then(|vector| cosine_of_vectors(vector, query))
        else {
            continue;
        };
        if best.is_none_or(|(highest, _)| score > highest) {
            best = Some((score, sentence));
        }
    }
    best.map(|(_, sentence)| sentence)
}

/// One sentence per element, terminators kept, in the order they were said.
///
/// A mark closes a sentence only when whitespace or the end of the chunk
/// follows it. So a decimal keeps its dot, a run of marks (`Wait?!`) closes
/// once at the end of the run, and a line break — a mark that is whitespace
/// itself — closes on its own.
///
/// An abbreviation before a space (`e.g. this`) does split, and the fragment
/// it leaves is not a sentence. Nothing reads it as one: the fragment competes
/// for the snippet on its own embedding, and three characters of `e.g.` score
/// below whichever sentence carries the subject.
fn sentences(chunk: &str) -> Vec<&str> {
    let mut sentences = Vec::new();
    let mut start = 0;
    let mut characters = chunk.char_indices().peekable();
    while let Some((index, character)) = characters.next() {
        if !SENTENCE_END_MARKS.contains(&character) {
            continue;
        }
        let closes = character.is_whitespace()
            || characters
                .peek()
                .is_none_or(|(_, next)| next.is_whitespace());
        if !closes {
            continue;
        }
        let end = index + character.len_utf8();
        let sentence = chunk[start..end].trim();
        if !sentence.is_empty() {
            sentences.push(sentence);
        }
        start = end;
    }
    let tail = chunk[start..].trim();
    if !tail.is_empty() {
        sentences.push(tail);
    }
    sentences
}

fn utc_now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_chunks_join_segments_without_splitting_one() {
        let segments = vec![
            "a".repeat(TARGET_CHUNK_CHARS - 10),
            "the pricing tier question came back".to_string(),
            "b".repeat(TARGET_CHUNK_CHARS),
        ];

        let chunks = chunk_transcript(&segments);

        assert_eq!(chunks.len(), 2, "{chunks:?}");
        assert!(
            chunks[0].ends_with("the pricing tier question came back"),
            "a segment that overshoots the target still lands whole"
        );
        assert_eq!(chunks[1], "b".repeat(TARGET_CHUNK_CHARS));
    }

    #[test]
    fn the_first_semantic_scan_can_find_newly_indexed_meetings_with_bounded_backfill() {
        use crate::meeting::store::workflow_core_tests::{meeting, store, transcript};

        let (_directory, store) = store();
        let older = meeting(&store, "Old meeting", 1000);
        transcript(&store, older, "The beef supplier was confirmed.");
        let newest = meeting(&store, "Newest meeting", 3000);
        transcript(&store, newest, "The supplier confirmed the price.");
        let middle = meeting(&store, "Middle meeting", 2000);
        transcript(&store, middle, "The deck goes out on Friday.");

        let revision = "synthetic-backfill-test";
        top_up_index(&store, revision, embed);
        let question = embed("supplier price").expect("known vocabulary");
        let matches = store
            .query_meetings_semantic(revision, None, 10, |blob| {
                cosine_similarity(blob, &question).filter(|score| *score >= SIMILARITY_FLOOR)
            })
            .expect("first query scans fresh vectors");
        assert_eq!(
            matches.iter().map(|row| row.session_id).collect::<Vec<_>>(),
            [newest]
        );
        assert_eq!(
            store.semantic_index_targets(revision, 3).expect("pending index targets"),
            [older]
        );
    }

    #[test]
    fn repeated_meeting_chunks_are_scored_once_without_losing_the_match() {
        use crate::meeting::store::workflow_core_tests::{meeting, store, transcript_segments};

        let (_directory, store) = store();
        let session_id = meeting(&store, "Repeated discussion", 1000);
        let repeated = "The beef supplier raised the price. ".repeat(20);
        transcript_segments(&store, session_id, &[&repeated, &repeated]);

        let revision = "synthetic-repeat-test";
        index_session(&store, revision, session_id, embed).expect("index repeated discussion");
        let question = embed("beef supplier price").expect("known vocabulary");
        let mut chunks_scored = 0;
        let matches = store
            .query_meetings_semantic(revision, None, 1, |blob| {
                chunks_scored += 1;
                cosine_similarity(blob, &question).filter(|score| *score >= SIMILARITY_FLOOR)
            })
            .expect("search repeated discussion");
        assert_eq!(matches.iter().map(|row| row.session_id).collect::<Vec<_>>(), [session_id]);
        assert_eq!(matches[0].snippet, &repeated[..320]);
        assert_eq!(chunks_scored, 1);
    }

    #[test]
    fn empty_and_blank_segments_produce_no_chunks() {
        assert!(chunk_transcript(&[]).is_empty());
        assert!(chunk_transcript(&["   ".to_string(), "\n".to_string()]).is_empty());
    }

    /// A stand-in for the static embedding table: one lane per word of a
    /// vocabulary this test writes, mean-pooled and normalised the way
    /// [`SemanticModel::encode`] normalises, and `None` for text holding no
    /// word it knows — the same answer the real encoder gives text of no known
    /// tokens.
    ///
    /// It reproduces the one property the sentence pick rests on: text about
    /// the query's words scores above text about other words. The real table
    /// is a 28.8MB download, and a test that runs only where somebody fetched
    /// it reports nothing about this machine.
    fn embed(text: &str) -> Option<Vec<f32>> {
        const VOCABULARY: [&str; 6] = ["beef", "supplier", "price", "deck", "friday", "tier"];

        let mut vector = vec![0.0_f32; VOCABULARY.len()];
        for word in text.split_whitespace() {
            let word = word.trim_matches(|character: char| !character.is_alphanumeric());
            if let Some(lane) = VOCABULARY
                .iter()
                .position(|known| known.eq_ignore_ascii_case(word))
            {
                vector[lane] += 1.0;
            }
        }
        let length = vector.iter().map(|lane| lane * lane).sum::<f32>().sqrt();
        (length > 0.0).then(|| vector.iter().map(|lane| lane / length).collect())
    }

    /// The defect this exists to close: a reader asked about beef and was
    /// handed 227 characters that never mention it.
    #[test]
    fn the_snippet_is_the_sentence_that_matched_not_the_chunk_around_it() {
        let query = embed("beef").expect("the query names a known word");

        let sentence = best_sentence(
            "The deck goes out on Friday. Our beef supplier raised the price again.",
            &query,
            embed,
        );

        assert_eq!(sentence, Some("Our beef supplier raised the price again."));
    }

    #[test]
    fn a_one_sentence_chunk_is_already_the_text_that_matched() {
        let query = embed("beef").expect("the query names a known word");

        assert_eq!(
            best_sentence("Our beef supplier raised the price.", &query, embed),
            None,
            "there is nothing to narrow, so the caller keeps the chunk it has"
        );
    }

    #[test]
    fn a_chunk_the_model_knows_no_word_of_keeps_its_own_text() {
        let query = embed("beef").expect("the query names a known word");

        assert_eq!(
            best_sentence("Zzz qqq. Xyzzy plugh.", &query, embed),
            None,
            "no sentence could be scored, so none of them may be called the match"
        );
    }

    #[test]
    fn a_mark_closes_a_sentence_only_when_space_or_nothing_follows_it() {
        assert_eq!(
            sentences("The tier is 3.5x cheaper. Wait?! Yes.\nSend the deck"),
            [
                "The tier is 3.5x cheaper.",
                "Wait?!",
                "Yes.",
                "Send the deck",
            ],
            "a decimal keeps its dot, a run of marks closes once, a line break \
             closes on its own, and an unterminated tail is still a sentence"
        );
    }

    /// The fixture model directory, the same one
    /// `managers::history::semantic`'s own tests use: `SONA_SEMANTIC_MODEL_DIR`
    /// or the conventional unpacked copy. Never the operator's application
    /// support directory — a test whose subject is whether *this* machine
    /// happens to have downloaded 28.8MB is a test that reports nothing.
    fn fixture_model_directory() -> Option<std::path::PathBuf> {
        let directory = std::path::PathBuf::from(
            std::env::var("SONA_SEMANTIC_MODEL_DIR")
                .unwrap_or_else(|_| "/tmp/potion8m".to_string()),
        );
        directory
            .join("model.safetensors")
            .is_file()
            .then_some(directory)
    }

    /// Every search asks [`HistoryManager::semantic_model`] for the model, and
    /// a pack runs a search behind a card, so the cost of loading it has to be
    /// paid once for the process and never again. Loading it per call would put
    /// a sha256 over thirty megabytes and a safetensors parse in front of every
    /// question a reader types.
    ///
    /// Residency is asserted by identity, not by duration:
    /// [`SemanticModelSlot::model`] memoises into a `Mutex<Option<Arc<_>>>`, so
    /// the claim is that two calls hand back the same allocation, and
    /// [`Arc::ptr_eq`] states exactly that. A wall-clock ratio would state it
    /// only on an idle machine, and would pass or fail on this one depending on
    /// how many other builds are running.
    ///
    /// Both halves assert. With a fixture on disk the memoised `Arc` is
    /// checked; without one the documented absent case is checked instead — an
    /// absent directory stays unloaded and is retried, which is what lets a
    /// finished background fetch take effect with no signalling. Neither branch
    /// is a no-op, so this never silently passes.
    #[test]
    fn the_recall_model_is_loaded_once_per_process_not_once_per_search() {
        use crate::managers::history::semantic::SemanticModelSlot;

        match fixture_model_directory() {
            Some(directory) => {
                let slot = SemanticModelSlot::without_fetch(directory.clone());
                let first = slot
                    .model()
                    .unwrap_or_else(|| panic!("the fixture at {} must load", directory.display()));
                let second = slot.model().expect("a memoised model stays loaded");
                assert!(
                    Arc::ptr_eq(&first, &second),
                    "a second search re-loaded the model instead of reusing the one in the slot"
                );
            }
            None => {
                let directory = std::env::temp_dir().join("sona-query-semantic-absent-model");
                let _ = std::fs::remove_dir_all(&directory);
                let slot = SemanticModelSlot::without_fetch(directory);
                assert!(
                    slot.model().is_none() && slot.model().is_none(),
                    "an absent model directory loads nothing and is retried, not cached as broken"
                );
            }
        }
    }
}
