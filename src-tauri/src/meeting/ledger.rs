//! The meeting ledger: every thread in a conversation, where it landed, and
//! the transcript quote that says so.
//!
//! Adapted from the `where-did-we-land` skill by gnurio, MIT licence,
//! <https://github.com/gnurio/where-did-we-land>. Taken from it: the
//! nine-state thread vocabulary, the receipt discipline (a state without a
//! verbatim quote does not ship), the four registers, the
//! word-counts-not-words privacy design, and the single self-contained HTML
//! page. See NOTICE for the licence text pointer.
//!
//! Two kinds of claim live in a ledger, and they are deliberately stored in
//! different places:
//!
//! * **Inferred states** — threads, open loops, commitments, stances. A model
//!   reads these out of the transcript, so each one carries a receipt, and
//!   they are cached inside the artifact revision that produced them.
//! * **Measured counts** — turns, seconds, word counts, talk share. These come
//!   from [`super::analytics`], which owns them, and are joined onto the ledger
//!   only when a page is rendered. Storing a copy here would give the same
//!   number two homes: a transcript edit moves the counts without making the
//!   model's reading of the conversation stale.
//!
//! The privacy invariant is upstream's and it is enforced by the wire type: a
//! rendered turn is `[speakerIndex, seconds, wordCount]`, three integers, so
//! there is no field a transcript word could be written into. The only
//! verbatim speech that reaches a page is a receipt quote.

use super::analytics::{MeetingTalkMetrics, Turn};
use super::types::{ArtifactCitation, SpeakerId, TranscriptSegmentId};
use super::words::normalized_words;
use crate::query::tools::STOPWORDS;
use serde::{Deserialize, Serialize};
use specta::Type;
use std::collections::{HashMap, HashSet};

const TEMPLATE: &str = include_str!("../../resources/ledger/ledger-template.html");

/// The block upstream's page reads its data out of, and the block
/// `check_ledger.py` looks for. Kept byte-identical so an upstream checker
/// still reads a Sona page.
const JSON_OPEN: &str = "<script type=\"application/json\" id=\"convo\">";
const JSON_CLOSE: &str = "</script>";

/// How many threads the first 22 characters of a label are matched on when
/// checking that an unresolved thread reached the open-loops table. Upstream's
/// number, kept so the two checkers agree.
const LABEL_MATCH_CHARS: usize = 22;

/// Where a thread ended up. Upstream's nine-state vocabulary, unchanged: the
/// states a reader can check a receipt against are the states a model is
/// allowed to pick from.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, Type, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LedgerThreadState {
    /// A choice was made and said out loud.
    Decided,
    /// One party's position was taken up by the other.
    Agreed,
    /// A named person owns a next step.
    Action,
    /// A social or admin thread that ran its course.
    Closed,
    /// Live, and explicitly unresolved.
    Open,
    /// Direction set, specifics missing.
    Partial,
    /// Addressed sideways; the question itself never got answered.
    Ambiguous,
    /// Raised out loud, no response.
    Unanswered,
    /// Died mid-thread on a topic switch.
    Dropped,
}

/// The three-way rollup the state chips and the stat band read. Nine states
/// are what a reader checks against a quote; three are what a glance needs.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum LedgerOutcome {
    Landed,
    Open,
    Dropped,
}

/// The outcome bar on a meeting's row: its substantive threads by where
/// they landed, and how many of them were choices and owned next steps.
/// Social and admin threads stay out, as they do from the landed count.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, Type)]
pub struct LedgerOutcomeCounts {
    pub landed: u32,
    pub open: u32,
    pub dropped: u32,
    pub decided: u32,
    pub actions: u32,
}

impl LedgerOutcomeCounts {
    pub fn tally(threads: impl IntoIterator<Item = (LedgerThreadState, bool)>) -> Self {
        let mut counts = Self::default();
        for (state, _) in threads.into_iter().filter(|(_, substantive)| *substantive) {
            match state.outcome() {
                LedgerOutcome::Landed => counts.landed += 1,
                LedgerOutcome::Open => counts.open += 1,
                LedgerOutcome::Dropped => counts.dropped += 1,
            }
            match state {
                LedgerThreadState::Decided | LedgerThreadState::Agreed => counts.decided += 1,
                LedgerThreadState::Action => counts.actions += 1,
                _ => {}
            }
        }
        counts
    }
}

impl std::ops::AddAssign for LedgerOutcomeCounts {
    fn add_assign(&mut self, other: Self) {
        self.landed += other.landed;
        self.open += other.open;
        self.dropped += other.dropped;
        self.decided += other.decided;
        self.actions += other.actions;
    }
}

impl LedgerThreadState {
    pub const fn outcome(self) -> LedgerOutcome {
        match self {
            Self::Decided | Self::Agreed | Self::Action | Self::Closed => LedgerOutcome::Landed,
            Self::Open | Self::Partial | Self::Ambiguous => LedgerOutcome::Open,
            Self::Unanswered | Self::Dropped => LedgerOutcome::Dropped,
        }
    }

    /// Whether a thread in this state belongs in the open-loops table.
    /// Upstream's `UNRESOLVED` set.
    pub const fn unresolved(self) -> bool {
        matches!(self, Self::Unanswered | Self::Dropped | Self::Ambiguous)
    }

    pub(crate) const fn wire(self) -> &'static str {
        match self {
            Self::Decided => "decided",
            Self::Agreed => "agreed",
            Self::Action => "action",
            Self::Closed => "closed",
            Self::Open => "open",
            Self::Partial => "partial",
            Self::Ambiguous => "ambiguous",
            Self::Unanswered => "unanswered",
            Self::Dropped => "dropped",
        }
    }
}

/// How firmly a commitment was made, read off the language used: "I'll do X"
/// is firm, "we should probably" is not.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, Type, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LedgerFirmness {
    Firm,
    Soft,
}

impl LedgerFirmness {
    pub(crate) const fn wire(self) -> &'static str {
        match self {
            Self::Firm => "Firm",
            Self::Soft => "Soft",
        }
    }
}

/// The quote a state was read from. `quote` is checked against the transcript
/// mechanically; `t_ms` and `citations` are derived from the cited segment, so
/// a model cannot move a receipt in time.
/// The first citation is the playback anchor; other citations retain context.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, Type)]
pub struct LedgerReceipt {
    pub quote: String,
    pub speaker: Option<String>,
    pub t_ms: u64,
    pub citations: Vec<ArtifactCitation>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, Type)]
pub struct LedgerThread {
    pub topic: String,
    pub state: LedgerThreadState,
    /// Small talk, agenda-setting and sign-off stay on the timeline and drop
    /// out of the landed score.
    pub substantive: bool,
    pub receipt: LedgerReceipt,
    pub owner: Option<String>,
}

/// A question that was asked out loud, and what happened instead of an answer.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, Type)]
pub struct LedgerOpenLoop {
    pub question: String,
    pub instead: String,
    pub at_ms: u64,
    pub citations: Vec<ArtifactCitation>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, Type)]
pub struct LedgerCommitment {
    pub who: String,
    pub what: String,
    pub firmness: LedgerFirmness,
    pub receipt: LedgerReceipt,
}

pub(super) fn deserialize_stance_target<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.filter(|target| target.trim() != "null"))
}

/// A position someone took or changed, and the counterpart it was taken up
/// from when the evidence names one.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, Type)]
pub struct LedgerStance {
    pub from: String,
    #[serde(default, deserialize_with = "deserialize_stance_target")]
    pub to: Option<String>,
    pub what: String,
    pub note: Option<String>,
    pub at_ms: u64,
    pub citations: Vec<ArtifactCitation>,
}

/// Whether every receipt in this ledger was found in the transcript. A ledger
/// whose model quoted words the transcript does not hold reaches `Degraded`
/// and carries the counts of what was removed rather than a softer word for
/// it.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, Type)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LedgerReceiptState {
    Verified,
    Degraded {
        dropped_threads: u32,
        dropped_commitments: u32,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, Type)]
pub struct MeetingLedger {
    /// What someone who read every row knows and the score cannot show.
    pub headline: String,
    pub threads: Vec<LedgerThread>,
    pub open_loops: Vec<LedgerOpenLoop>,
    pub commitments: Vec<LedgerCommitment>,
    pub stances: Vec<LedgerStance>,
    /// What would make a reader wrong to trust this ledger.
    pub caveats: Vec<String>,
    pub receipts: LedgerReceiptState,
}

impl MeetingLedger {
    /// Threads that count towards the landed score.
    pub fn substantive_threads(&self) -> impl Iterator<Item = &LedgerThread> {
        self.threads.iter().filter(|thread| thread.substantive)
    }

    pub fn landed_count(&self) -> usize {
        self.substantive_threads()
            .filter(|thread| thread.state.outcome() == LedgerOutcome::Landed)
            .count()
    }
}

/// One line of a transcript as a receipt is named from it: who says it, and
/// its words folded the way a quote is checked against them.
pub(crate) struct SpokenLine {
    pub(crate) speaker: SpeakerId,
    pub(crate) folded: String,
}

/// The words that say what a line is about.
pub(crate) fn subject_words(text: &str) -> HashSet<String> {
    normalized_words(text)
        .into_iter()
        .filter(|word| STOPWORDS.binary_search(&word.as_str()).is_err())
        .collect()
}

pub(crate) fn shared_subject(topic: &str, other: &str) -> bool {
    let (topic, other) = (subject_words(topic), subject_words(other));
    (!topic.is_empty() && topic == other) || topic.intersection(&other).count() >= 2
}

fn commitment_anchor(
    commitment: &LedgerCommitment,
    lines: &HashMap<TranscriptSegmentId, SpokenLine>,
) -> Option<u64> {
    let receipt = &commitment.receipt;
    let [first, last] = receipt.citations.as_slice() else {
        return None;
    };
    let (opening, closing) = receipt
        .quote
        .split_once(" … ")
        .or_else(|| receipt.quote.split_once(" ... "))?;
    let first_quote = fold(opening);
    let last_quote = fold(closing);
    if first.start_offset_ns >= last.start_offset_ns
        || fold(&commitment.what) != last_quote
        || !lines.get(&first.segment_id)?.folded.contains(&first_quote)
        || !lines.get(&last.segment_id)?.folded.contains(&last_quote)
    {
        return None;
    }
    Some(last.start_offset_ns / 1_000_000)
}

/// Each receipt names the person who spoke the cited lines its quote is
/// taken from, read from the transcript and never from the model, which
/// leaves a placeholder name out when its rules say to. A quote taken from
/// more than one voice, or a receipt citing a line nobody was assigned to,
/// names nobody.
pub(crate) fn attribute_receipts(
    ledger: &mut MeetingLedger,
    lines: &HashMap<TranscriptSegmentId, SpokenLine>,
    speaker_names: &HashMap<SpeakerId, String>,
) {
    for commitment in &mut ledger.commitments {
        if let Some(anchor) = commitment_anchor(commitment, lines) {
            for thread in &mut ledger.threads {
                if thread.state == LedgerThreadState::Action
                    && thread.receipt.quote == commitment.receipt.quote
                    && thread.receipt.citations == commitment.receipt.citations
                {
                    thread.receipt.citations.swap(0, 1);
                    thread.receipt.t_ms = anchor;
                }
            }
            commitment.receipt.citations.swap(0, 1);
            commitment.receipt.t_ms = anchor;
        }
    }
    for receipt in receipts_mut(ledger) {
        receipt.speaker = quoted_speaker(receipt, lines, speaker_names);
    }
}

/// Names a stored ledger's receipts again the way [`attribute_receipts`]
/// named them when it was written, by the names the speakers have now. The
/// ledger keeps the name it was written with, so a speaker renamed or merged
/// since would otherwise still read "Speaker 1" on every row the ledger
/// feeds. A receipt citing nothing, or a line `lines` does not hold because
/// the transcript was replaced since, keeps the name it has.
pub(crate) fn rename_receipt_speakers(
    ledger: &mut MeetingLedger,
    lines: &HashMap<TranscriptSegmentId, SpokenLine>,
    speaker_names: &HashMap<SpeakerId, String>,
) {
    for receipt in receipts_mut(ledger) {
        let lines_still_there = !receipt.citations.is_empty()
            && receipt
                .citations
                .iter()
                .all(|citation| lines.contains_key(&citation.segment_id));
        if lines_still_there {
            receipt.speaker = quoted_speaker(receipt, lines, speaker_names);
        }
    }
}

fn receipts_mut(ledger: &mut MeetingLedger) -> impl Iterator<Item = &mut LedgerReceipt> {
    let threads = ledger.threads.iter_mut().map(|thread| &mut thread.receipt);
    let commitments = ledger
        .commitments
        .iter_mut()
        .map(|commitment| &mut commitment.receipt);
    threads.chain(commitments)
}

fn quoted_speaker(
    receipt: &LedgerReceipt,
    lines: &HashMap<TranscriptSegmentId, SpokenLine>,
    speaker_names: &HashMap<SpeakerId, String>,
) -> Option<String> {
    let mut cited = receipt
        .citations
        .iter()
        .map(|citation| Some((citation.start_offset_ns, lines.get(&citation.segment_id)?)))
        .collect::<Option<Vec<_>>>()?;
    cited.sort_by_key(|&(start, _)| start);
    let texts: Vec<&str> = cited.iter().map(|(_, line)| line.folded.as_str()).collect();
    let mut names = cited
        .iter()
        .zip(quoted_lines(&receipt.quote, &texts))
        .filter(|&(_, quoted)| quoted)
        .map(|((_, line), _)| speaker_names.get(&line.speaker));
    let first = names.next()??;
    names.all(|name| name == Some(first)).then(|| first.clone())
}

/// Which of the cited `lines`, folded and in transcript order, `quote` is
/// taken from: each line holding one of its fragments, or the lines a
/// fragment runs across. A receipt often cites the question beside the
/// answer it quotes, two voices where its quote is one. Every line when no
/// fragment is found in them.
fn quoted_lines(quote: &str, lines: &[&str]) -> Vec<bool> {
    let joined = lines.join(" ");
    let mut quoted = vec![false; lines.len()];
    for fragment in fragments(&fold(quote)) {
        let mut found = false;
        for (marked, line) in quoted.iter_mut().zip(lines) {
            if line.contains(fragment) {
                *marked = true;
                found = true;
            }
        }
        if found {
            continue;
        }
        let Some(start) = joined.find(fragment) else {
            continue;
        };
        let end = start + fragment.len();
        let mut line_start = 0;
        for (marked, line) in quoted.iter_mut().zip(lines) {
            let line_end = line_start + line.len();
            *marked |= line_start < end && start < line_end;
            line_start = line_end + 1;
        }
    }
    if !quoted.contains(&true) {
        quoted.fill(true);
    }
    quoted
}

// ── verbatim receipts ───────────────────────────────────────────────────────
//
// The one assertion that catches an invented quote, ported from upstream's
// `check_ledger.py::check_quotes_verbatim`. It runs on this side of the model,
// not inside it: a model asked whether it copied a quote correctly will say
// yes.

/// Fold the transcript and a receipt onto common ground: smart quotes, dashes
/// and ellipses to their ASCII spellings, runs of whitespace to one space,
/// case away. Upstream's `_norm`, minus its leading NFKC pass — Sona carries
/// no Unicode normalisation crate, and the pairs below are the substitutions
/// that decide a receipt match in practice.
pub(crate) fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space_pending = false;
    for character in text.chars() {
        if character.is_whitespace() {
            space_pending = !out.is_empty();
            continue;
        }
        if space_pending {
            out.push(' ');
            space_pending = false;
        }
        match character {
            '\u{2018}' | '\u{2019}' => out.push('\''),
            '\u{201C}' | '\u{201D}' => out.push('"'),
            '\u{2013}' | '\u{2014}' => out.push('-'),
            '\u{2026}' => out.push_str("..."),
            _ => out.extend(character.to_lowercase()),
        }
    }
    out
}

/// The transcript a receipt is checked against: the same evidence text the
/// model was shown, folded and joined. Built from the prompt's evidence rather
/// than from the database, so a receipt taken from a truncated segment still
/// matches the text it was actually read from.
pub(crate) fn fold_haystack<'a>(texts: impl Iterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for text in texts {
        let folded = fold(text);
        if folded.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&folded);
    }
    out
}

/// A receipt may stitch two stretches of speech together with an ellipsis or a
/// spaced dash. Every fragment on either side of the join still has to exist in
/// the source.
fn fragments(folded_quote: &str) -> impl Iterator<Item = &str> {
    folded_quote
        .split("...")
        .flat_map(|part| part.split(" - "))
        .map(str::trim)
        .filter(|fragment| !fragment.is_empty())
}

/// Whether `quote` appears in the transcript, character for character once both
/// sides are folded.
///
/// Diverges from upstream in one direction only: upstream skips fragments of 25
/// characters or fewer, which leaves a short receipt unchecked. Every fragment
/// is checked here, because a short receipt is exactly where an invented quote
/// hides, and a quote that folds to nothing is not evidence of anything.
pub(crate) fn quote_is_verbatim(quote: &str, folded_haystack: &str) -> bool {
    let folded = fold(quote);
    let mut checked = 0_usize;
    for fragment in fragments(&folded) {
        checked += 1;
        if !folded_haystack.contains(fragment) {
            return false;
        }
    }
    checked > 0
}

/// How many receipts in this ledger are not in the transcript. Zero is the only
/// number a ledger ships with; anything else is degraded.
#[cfg(test)]
pub(crate) fn unverified_receipts(ledger: &MeetingLedger, folded_haystack: &str) -> usize {
    let threads = ledger
        .threads
        .iter()
        .filter(|thread| !quote_is_verbatim(&thread.receipt.quote, folded_haystack))
        .count();
    let commitments = ledger
        .commitments
        .iter()
        .filter(|commitment| !quote_is_verbatim(&commitment.receipt.quote, folded_haystack))
        .count();
    threads + commitments
}

/// Remove every claim whose receipt is not in the transcript and say how many
/// went, in the ledger's own caveats. Nothing unverified ships; nothing is
/// quietly dropped either.
pub(crate) fn degrade_unverified(ledger: &mut MeetingLedger, folded_haystack: &str) {
    let threads_before = ledger.threads.len();
    let commitments_before = ledger.commitments.len();
    ledger
        .threads
        .retain(|thread| quote_is_verbatim(&thread.receipt.quote, folded_haystack));
    ledger
        .commitments
        .retain(|commitment| quote_is_verbatim(&commitment.receipt.quote, folded_haystack));
    let dropped_threads = u32::try_from(threads_before - ledger.threads.len()).unwrap_or(u32::MAX);
    let dropped_commitments =
        u32::try_from(commitments_before - ledger.commitments.len()).unwrap_or(u32::MAX);
    if dropped_threads == 0 && dropped_commitments == 0 {
        return;
    }
    ledger.caveats.push(format!(
        "Receipts not found in this transcript, removed — threads {dropped_threads}, commitments {dropped_commitments}."
    ));
    ledger.receipts = LedgerReceiptState::Degraded {
        dropped_threads,
        dropped_commitments,
    };
}

/// How many threads in a row under one topic make a ledger reply being written
/// a copy of its transcript. The local model has written one thread per line
/// of a part, 27 in a row under its opening topic, until its answer ran out.
/// A finished reply can give one subject a question, a decision and an action
/// under one topic, so the run that stops a reply is well past that.
const RUNAWAY_TOPIC_RUN: usize = 8;

/// Whether a ledger reply still being written has turned into a copy of its
/// transcript, so the rest of it is time spent on an answer that will be cut
/// at its allowance and read again in halves.
pub(crate) fn runs_away(reply: &str) -> bool {
    let mut previous = None;
    let mut run = 0;
    for topic in reply.split("\"topic\"").skip(1).filter_map(string_value) {
        run = if previous == Some(topic) { run + 1 } else { 1 };
        if run == RUNAWAY_TOPIC_RUN {
            return true;
        }
        previous = Some(topic);
    }
    false
}

/// The JSON string after a key's colon, as written, or `None` while it is
/// still being written.
fn string_value(after_key: &str) -> Option<&str> {
    let value = after_key
        .trim_start()
        .strip_prefix(':')?
        .trim_start()
        .strip_prefix('"')?;
    let mut escaped = false;
    for (index, character) in value.char_indices() {
        match character {
            '"' if !escaped => return Some(&value[..index]),
            '\\' => escaped = !escaped,
            _ => escaped = false,
        }
    }
    None
}

// ── the page ────────────────────────────────────────────────────────────────
//
// Upstream's field names, because the template's reader is upstream's and
// keeping the names identical keeps the divergence auditable. The fields the
// eval grades against upstream's rubric are visible to the crate; the rest
// are the page's own.

#[derive(Serialize)]
pub(crate) struct PageMeta {
    title: String,
    kind: String,
    source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    date: Option<String>,
    start: u64,
    pub(crate) end: u64,
    headline: String,
    /// Not upstream's: a Sona ledger states on the page whether its own
    /// receipt check passed, because the check runs unattended.
    receipts: &'static str,
}

#[derive(Serialize)]
struct PageParticipant {
    name: String,
}

#[derive(Serialize)]
pub(crate) struct PageTopic {
    pub(crate) label: String,
    /// `[fromSeconds, toSeconds, speakerIndex]`, one entry per cited stretch.
    /// Two entries mean the subject was left and came back.
    pub(crate) segs: Vec<(u64, u64, i32)>,
    state: &'static str,
    outcome: &'static str,
    substantive: bool,
    quote: String,
    who: String,
    ts: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
}

#[derive(Serialize)]
struct PageOpenLoop {
    at: String,
    question: String,
    instead: String,
}

#[derive(Serialize)]
struct PageCommitment {
    owner: String,
    what: String,
    at: String,
    firmness: &'static str,
    quote: String,
}

#[derive(Serialize)]
struct PageStance {
    at: String,
    from: String,
    to: Option<String>,
    what: String,
    note: String,
}

/// One speaker's measured airtime, copied out of [`MeetingTalkMetrics`]
/// without arithmetic. The page displays these numbers; it does not derive
/// them, so the page and the app can never disagree.
#[derive(Serialize)]
pub(crate) struct PageTalkShare {
    pub(crate) name: String,
    #[serde(rename = "sharePermille")]
    pub(crate) share_permille: u32,
    #[serde(rename = "speakingSeconds")]
    speaking_seconds: u64,
    #[serde(rename = "turnCount")]
    pub(crate) turn_count: u32,
    #[serde(rename = "longestMonologueSeconds")]
    longest_monologue_seconds: u64,
}

#[derive(Serialize)]
pub(crate) struct LedgerPage {
    pub(crate) meta: PageMeta,
    participants: Vec<PageParticipant>,
    /// `[speakerIndex, secondsFromStart, wordCount]`. Three integers: the
    /// privacy invariant is the type, not a runtime check. An unattributable
    /// turn carries speaker index `-1` and is left out of the counts.
    pub(crate) turns: Vec<(i32, u64, u32)>,
    pub(crate) topics: Vec<PageTopic>,
    #[serde(rename = "openLoops")]
    open_loops: Vec<PageOpenLoop>,
    commitments: Vec<PageCommitment>,
    stances: Vec<PageStance>,
    #[serde(rename = "talkShare")]
    pub(crate) talk_share: Vec<PageTalkShare>,
    caveats: Vec<String>,
    /// Measured, and shown in the footer.
    #[serde(rename = "interactionCount")]
    interaction_count: u32,
    #[serde(rename = "medianSwitchGapMs", skip_serializing_if = "Option::is_none")]
    median_switch_gap_ms: Option<u64>,
}

/// Everything measured that a page needs, gathered by the caller so this
/// module computes no metric of its own.
pub(crate) struct LedgerPageInput<'a> {
    pub title: &'a str,
    /// The notes template's human label — upstream's `meta.kind`.
    pub kind: &'a str,
    /// `YYYY-MM-DD`. Upstream reads a date only out of the transcript's own
    /// content; Sona recorded the meeting, so its own clock is that content.
    pub date: Option<String>,
    pub duration_ns: u64,
    pub ledger: &'a MeetingLedger,
    pub talk: &'a MeetingTalkMetrics,
    /// Merged speaking turns, from `analytics::merge_turns`. The same list the
    /// talk metrics were counted from.
    pub turns: &'a [Turn],
    pub speaker_names: &'a HashMap<SpeakerId, String>,
    pub segment_speakers: &'a HashMap<TranscriptSegmentId, SpeakerId>,
}

pub(crate) fn mmss(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

const fn seconds(nanos: u64) -> u64 {
    nanos / 1_000_000_000
}

pub(crate) fn build_page(input: LedgerPageInput<'_>) -> LedgerPage {
    let end = seconds(input.duration_ns);
    // Speaker order is the analytics order — most speech first — so the page
    // and the app's analytics strip colour the same person the same way.
    let order: HashMap<SpeakerId, i32> = input
        .talk
        .speakers
        .iter()
        .enumerate()
        .map(|(index, share)| (share.speaker_id, i32::try_from(index).unwrap_or(i32::MAX)))
        .collect();
    let name_of = |speaker_id: SpeakerId| -> String {
        input
            .speaker_names
            .get(&speaker_id)
            .cloned()
            .unwrap_or_else(|| format!("Speaker {}", &speaker_id.uuid().to_string()[..8]))
    };
    let index_of = |speaker_id: SpeakerId| -> i32 { order.get(&speaker_id).copied().unwrap_or(-1) };

    let participants = input
        .talk
        .speakers
        .iter()
        .map(|share| PageParticipant {
            name: name_of(share.speaker_id),
        })
        .collect();
    let turns = input
        .turns
        .iter()
        .map(|turn| {
            (
                index_of(turn.speaker_id),
                seconds(turn.start_offset_ns).min(end),
                turn.word_count,
            )
        })
        .collect();
    let talk_share = input
        .talk
        .speakers
        .iter()
        .map(|share| PageTalkShare {
            name: name_of(share.speaker_id),
            share_permille: share.share_permille,
            speaking_seconds: seconds(share.speaking_ns),
            turn_count: share.turn_count,
            longest_monologue_seconds: seconds(share.longest_monologue_ns),
        })
        .collect();

    let segs_of = |receipt: &LedgerReceipt| -> Vec<(u64, u64, i32)> {
        let mut segs: Vec<(u64, u64, i32)> = receipt
            .citations
            .iter()
            .map(|citation| {
                let from = seconds(citation.start_offset_ns).min(end.saturating_sub(1));
                let to = seconds(citation.end_offset_ns).clamp(from + 1, end.max(from + 1));
                let speaker = input
                    .segment_speakers
                    .get(&citation.segment_id)
                    .copied()
                    .map_or(0, index_of)
                    .max(0);
                (from, to, speaker)
            })
            .collect();
        segs.sort_unstable();
        segs.dedup();
        segs
    };

    let topics = input
        .ledger
        .threads
        .iter()
        .map(|thread| PageTopic {
            label: thread.topic.clone(),
            segs: segs_of(&thread.receipt),
            state: thread.state.wire(),
            outcome: match thread.state.outcome() {
                LedgerOutcome::Landed => "landed",
                LedgerOutcome::Open => "open",
                LedgerOutcome::Dropped => "dropped",
            },
            substantive: thread.substantive,
            quote: thread.receipt.quote.clone(),
            who: thread.receipt.speaker.clone().unwrap_or_default(),
            ts: mmss(thread.receipt.t_ms / 1_000),
            owner: thread.owner.clone(),
        })
        .collect();
    let open_loops: Vec<PageOpenLoop> = input
        .ledger
        .open_loops
        .iter()
        .map(|loop_| PageOpenLoop {
            at: mmss(loop_.at_ms / 1_000),
            question: loop_.question.clone(),
            instead: loop_.instead.clone(),
        })
        .collect();
    let commitments = input
        .ledger
        .commitments
        .iter()
        .map(|commitment| PageCommitment {
            owner: commitment.who.clone(),
            what: commitment.what.clone(),
            at: mmss(commitment.receipt.t_ms / 1_000),
            firmness: commitment.firmness.wire(),
            quote: commitment.receipt.quote.clone(),
        })
        .collect();
    let stances = input
        .ledger
        .stances
        .iter()
        .map(|stance| PageStance {
            at: mmss(stance.at_ms / 1_000),
            from: stance.from.clone(),
            to: stance.to.clone(),
            what: stance.what.clone(),
            note: stance.note.clone().unwrap_or_default(),
        })
        .collect();

    LedgerPage {
        meta: PageMeta {
            title: input.title.to_string(),
            kind: input.kind.to_string(),
            source: "Sona local capture".to_string(),
            date: input.date,
            start: 0,
            end,
            headline: input.ledger.headline.clone(),
            receipts: match input.ledger.receipts {
                LedgerReceiptState::Verified => "verified",
                LedgerReceiptState::Degraded { .. } => "degraded",
            },
        },
        participants,
        turns,
        topics,
        open_loops,
        commitments,
        stances,
        talk_share,
        caveats: input.ledger.caveats.clone(),
        interaction_count: input.talk.interaction_count,
        median_switch_gap_ms: input.talk.median_switch_gap_ms,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LedgerRenderError {
    Serialize,
    Template,
}

/// Write the page: upstream's template with its `#convo` block replaced by
/// this ledger's JSON, and nothing else changed.
pub(crate) fn render_html(page: &LedgerPage) -> Result<String, LedgerRenderError> {
    let json = serde_json::to_string(page).map_err(|_| LedgerRenderError::Serialize)?;
    // A receipt containing `</script>` would end the data block early. `\/` is
    // a legal JSON escape for `/`, so escaping every `</` keeps the JSON
    // byte-for-byte equivalent and the block intact.
    let json = json.replace("</", "<\\/");
    let open = TEMPLATE
        .find(JSON_OPEN)
        .ok_or(LedgerRenderError::Template)?
        + JSON_OPEN.len();
    let close = TEMPLATE[open..]
        .find(JSON_CLOSE)
        .ok_or(LedgerRenderError::Template)?
        + open;
    let mut page_html = String::with_capacity(TEMPLATE.len() + json.len());
    page_html.push_str(&TEMPLATE[..open]);
    page_html.push('\n');
    page_html.push_str(&json);
    page_html.push('\n');
    page_html.push_str(&TEMPLATE[close..]);
    Ok(page_html)
}

// ── the structural checks ───────────────────────────────────────────────────
//
// Upstream's `scripts/check_ledger.py`, which a person runs on a finished page
// and then fixes what it finds. Nobody runs anything by hand here, so the
// checks run at the acceptance seam, on the page this ledger would render as,
// and what they find is logged and, where a reader can weigh it, written into
// the ledger's own caveats. Nothing here rejects a ledger the receipt
// discipline above has accepted.
//
// Some of upstream's checks have no port because they cannot fail on this
// side: `check_no_transcript` (a rendered turn is three integers by type),
// the state half of `check_receipts` (`LedgerThreadState` is an enum), the
// speaker-index half of `check_geometry` (the page resolves every index
// itself), and `check_meta_date` (the exporter formats the date itself). The
// number-clash half of `check_headline_news` is not ported: the prompt
// forbids the repeat, and the check needs a number-word parser that would
// be the largest thing in this section for the least likely failure.

/// A turn is a whole speaking turn, not a subtitle cue. The ceiling is a turn
/// every two seconds for the whole meeting, more than people take: two-party
/// telephone calls average about 9 speaker changes a minute (Switchboard, in
/// Levinson and Torreira 2015), and a five-person huddle measured 12. A
/// cue-shaped transcript runs to 80 a minute and more. Upstream's ceiling of
/// 8 flagged ordinary conversation as cue-shaped. An under-split transcript
/// falls through the floor.
const TURNS_PER_MINUTE_MAX: f64 = 30.0;
const TURNS_PER_MINUTE_MIN: f64 = 0.8;

/// One line `check_ledger.py` would have printed with a cross beside it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum CheckFailure {
    /// `check_turn_count`: the page's time axis has no length.
    NoDuration,
    /// `check_turn_count`: turns per minute outside the bounds above.
    TurnDensity { turns: usize, seconds: u64 },
    /// `check_receipts` and `check_quotes_verbatim`: a receipt that is empty
    /// or not in the transcript, by the matcher above.
    UnverifiedReceipt { label: String },
    /// `check_open_loops`: threads left unresolved that never reached the
    /// open-loops table.
    UnlistedUnresolved { count: usize },
    /// `check_geometry`: a cited stretch, in seconds, that does not run
    /// forwards inside the meeting.
    Geometry { label: String, from: u64, to: u64 },
    /// `check_headline_news`: the page opens on nothing.
    MissingHeadline,
}

impl CheckFailure {
    /// What a reader is told, for the failures a reader can weigh. The rest
    /// describe a ledger that never reaches one: an invented receipt is
    /// removed at the seam and an empty headline is refused at validation.
    pub(crate) fn caveat(&self) -> Option<String> {
        match self {
            Self::TurnDensity { turns, seconds } => {
                let clock = mmss(*seconds);
                Some(if turns_per_minute(*turns, *seconds) > TURNS_PER_MINUTE_MAX {
                    format!("Turn count looks cue-shaped: {turns} turns in {clock} is more than a conversation has, so turn counts and talk share are counted over fragments rather than turns.")
                } else {
                    format!("Turn count looks under-split: {turns} turns in {clock} is fewer than a conversation has, so turn counts and talk share are counted over runs longer than one turn.")
                })
            }
            Self::UnlistedUnresolved { count } => Some(format!(
                "Unresolved threads absent from the open-loops table: {count}. Their state was read from a receipt; the question they left open was not written down."
            )),
            Self::NoDuration
            | Self::UnverifiedReceipt { .. }
            | Self::Geometry { .. }
            | Self::MissingHeadline => None,
        }
    }
}

/// Both counts fit a `u32` for any meeting that was recorded, and a `u32` is
/// exact in an `f64`; one that does not is pinned at the top.
fn turns_per_minute(turns: usize, seconds: u64) -> f64 {
    let turns = f64::from(u32::try_from(turns).unwrap_or(u32::MAX));
    let seconds = f64::from(u32::try_from(seconds).unwrap_or(u32::MAX));
    turns / (seconds / 60.0)
}

/// Upstream's `check_open_loops`: every thread left unanswered, dropped or
/// answered sideways is supposed to reach the open-loops table. A thread is
/// listed when the table names it, by the head of its label or by the moment
/// it is cited at, so a question phrased differently from its thread still
/// counts. Counted rather than refused, because the alternative is inventing
/// the question nobody wrote down.
fn unlisted_unresolved(ledger: &MeetingLedger) -> usize {
    let listed = ledger
        .open_loops
        .iter()
        .map(|loop_| {
            format!(
                "{} {} {}",
                mmss(loop_.at_ms / 1_000),
                fold(&loop_.question),
                fold(&loop_.instead)
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    ledger
        .threads
        .iter()
        .filter(|thread| thread.state.unresolved())
        .filter(|thread| {
            let topic = fold(&thread.topic);
            let head: String = topic.chars().take(LABEL_MATCH_CHARS).collect();
            !head.is_empty()
                && !listed.contains(&head)
                && !listed.contains(&mmss(thread.receipt.t_ms / 1_000))
        })
        .count()
}

/// Every check upstream runs on a finished page, run on the page this ledger
/// would render as. `folded_haystack` is the transcript as [`fold_haystack`]
/// prepares it: the same text the receipts were accepted against.
pub(crate) fn check(
    ledger: &MeetingLedger,
    page: &LedgerPage,
    folded_haystack: &str,
) -> Vec<CheckFailure> {
    let mut failures = Vec::new();
    let end = page.meta.end;
    if end == 0 {
        failures.push(CheckFailure::NoDuration);
    } else {
        let turns = page.turns.len();
        if !(TURNS_PER_MINUTE_MIN..=TURNS_PER_MINUTE_MAX).contains(&turns_per_minute(turns, end)) {
            failures.push(CheckFailure::TurnDensity {
                turns,
                seconds: end,
            });
        }
    }
    let receipts = ledger
        .threads
        .iter()
        .map(|thread| (thread.topic.as_str(), &thread.receipt))
        .chain(
            ledger
                .commitments
                .iter()
                .map(|commitment| (commitment.what.as_str(), &commitment.receipt)),
        );
    for (label, receipt) in receipts {
        if !quote_is_verbatim(&receipt.quote, folded_haystack) {
            failures.push(CheckFailure::UnverifiedReceipt {
                label: label.to_string(),
            });
        }
        // The page clamps a cited stretch onto its axis rather than refusing
        // it, so the citation is what is checked: a stretch the page had to
        // move is drawn at a time it did not happen.
        for citation in &receipt.citations {
            let to = seconds(citation.end_offset_ns);
            if citation.start_offset_ns >= citation.end_offset_ns || to > end {
                failures.push(CheckFailure::Geometry {
                    label: label.to_string(),
                    from: seconds(citation.start_offset_ns),
                    to,
                });
            }
        }
    }
    let unlisted = unlisted_unresolved(ledger);
    if unlisted > 0 {
        failures.push(CheckFailure::UnlistedUnresolved { count: unlisted });
    }
    if ledger.headline.trim().is_empty() {
        failures.push(CheckFailure::MissingHeadline);
    }
    failures
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meeting::analytics::{talk_metrics, AnalyticsSegment};

    const TRANSCRIPT: &str = "I've got a bunch of I think low-level updates for the first the tasks improvement stuff. We never actually said which tier the trial converts into. I'll draft the tier comparison by Friday.";

    fn citation(segment_id: TranscriptSegmentId, start_ns: u64, end_ns: u64) -> ArtifactCitation {
        ArtifactCitation {
            segment_id,
            start_offset_ns: start_ns,
            end_offset_ns: end_ns,
        }
    }

    fn receipt(quote: &str, segment_id: TranscriptSegmentId) -> LedgerReceipt {
        LedgerReceipt {
            quote: quote.to_string(),
            speaker: Some("Dana".to_string()),
            t_ms: 252_000,
            citations: vec![citation(segment_id, 252_000_000_000, 260_000_000_000)],
        }
    }

    fn ledger(threads: Vec<LedgerThread>) -> MeetingLedger {
        MeetingLedger {
            headline: "Pricing came back at the end and is open again.".to_string(),
            threads,
            open_loops: Vec::new(),
            commitments: Vec::new(),
            stances: Vec::new(),
            caveats: Vec::new(),
            receipts: LedgerReceiptState::Verified,
        }
    }

    fn thread(quote: &str, state: LedgerThreadState) -> LedgerThread {
        LedgerThread {
            topic: "Pricing tiers".to_string(),
            state,
            substantive: true,
            receipt: receipt(quote, TranscriptSegmentId::new()),
            owner: None,
        }
    }

    #[test]
    fn an_action_and_commitment_share_the_current_promise_anchor() {
        let speaker = SpeakerId::new();
        let old = TranscriptSegmentId::from_uuid(
            uuid::Uuid::parse_str("018db477-171a-481b-967a-1a72344736cd").unwrap(),
        );
        let promise = TranscriptSegmentId::from_uuid(
            uuid::Uuid::parse_str("84d31113-8584-45c7-ac64-d77c229aa7ec").unwrap(),
        );
        let revision = TranscriptSegmentId::from_uuid(
            uuid::Uuid::parse_str("e2ec30c1-fcbc-4b32-b82c-4696404c7109").unwrap(),
        );
        let first =
            "Then the public launch of the harbour map moves to March 14 instead of March 1.";
        let last = "I will call the supplier tomorrow and ask for a quote on the smaller fixture.";
        let later = "One more change, the public launch of the harbour map moves again, to March 21, because the council meets late.";
        let old_citation = citation(old, 25_876_116_667, 30_766_116_667);
        let promise_citation = citation(promise, 56_056_116_667, 60_406_116_667);
        let revision_citation = citation(revision, 75_796_116_667, 82_996_116_667);
        let source = LedgerReceipt {
            quote: format!("{first} … {last}"),
            speaker: Some("Speaker 1".to_owned()),
            t_ms: 25_876,
            citations: vec![old_citation.clone(), promise_citation.clone()],
        };
        let history = LedgerReceipt {
            quote: format!("{first} ... {later}"),
            speaker: Some("Speaker 1".to_owned()),
            t_ms: 25_876,
            citations: vec![old_citation.clone(), revision_citation],
        };
        let mut subject = ledger(vec![
            LedgerThread {
                topic: "fixture cost".to_owned(),
                state: LedgerThreadState::Action,
                substantive: true,
                receipt: source.clone(),
                owner: Some("Speaker 1".to_owned()),
            },
            LedgerThread {
                topic: "harbour map launch".to_owned(),
                state: LedgerThreadState::Closed,
                substantive: true,
                receipt: history.clone(),
                owner: None,
            },
        ]);
        subject.commitments.push(LedgerCommitment {
            who: "Speaker 1".to_owned(),
            what: last.to_owned(),
            firmness: LedgerFirmness::Firm,
            receipt: source,
        });
        let lines = [(old, first), (promise, last), (revision, later)]
            .into_iter()
            .map(|(id, text)| {
                (
                    id,
                    SpokenLine {
                        speaker,
                        folded: fold(text),
                    },
                )
            })
            .collect();
        let names = HashMap::from([(speaker, "Speaker 1".to_owned())]);
        let expected = LedgerReceipt {
            quote: format!("{first} … {last}"),
            speaker: Some("Speaker 1".to_owned()),
            t_ms: 56_056,
            citations: vec![promise_citation, old_citation],
        };
        let mut unproven_return = subject.clone();
        unproven_return.threads[1].receipt.quote = first.to_owned();
        let mut paraphrased = subject.clone();
        paraphrased.commitments[0].what = "Call the supplier".to_owned();
        let original = paraphrased.commitments[0].receipt.clone();
        attribute_receipts(&mut paraphrased, &lines, &names);
        assert_eq!(paraphrased.commitments[0].receipt, original);
        assert_eq!(paraphrased.threads[0].receipt, original);
        attribute_receipts(&mut subject, &lines, &names);
        assert_eq!(subject.threads[0].receipt.t_ms, 56_056);
        assert_eq!(subject.commitments[0].receipt, expected);
        assert_eq!(subject.threads[0].receipt, expected);
        attribute_receipts(&mut unproven_return, &lines, &names);
        assert_eq!(unproven_return.commitments[0].receipt, expected);
        assert_eq!(unproven_return.threads[0].receipt, expected);
        assert_eq!(subject.threads[1].receipt, history);
        attribute_receipts(&mut subject, &lines, &names);
        assert_eq!(subject.commitments[0].receipt, expected);
        assert_eq!(subject.threads[0].receipt, expected);
    }

    #[test]
    fn action_receipts_keep_prior_promises_and_related_context() {
        let jordan = SpeakerId::new();
        let casey = SpeakerId::new();
        let first = TranscriptSegmentId::new();
        let second = TranscriptSegmentId::new();
        let returning = TranscriptSegmentId::new();
        let supplier =
            "I will call the supplier tomorrow and ask for a quote on the smaller fixture.";
        for (earlier, current, returned, other_topic) in [
            (
                "Casey, please send the quarterly report by Friday.",
                "I’ll deliver it Monday.",
                "The quarterly report is now due Monday.",
                "quarterly report",
            ),
            (
                "I will contact the vendor before Friday.",
                supplier,
                "The vendor is ready.",
                "contact the vendor",
            ),
            (
                "Will you call the supplier for a quote?",
                supplier,
                "The supplier is ready.",
                "supplier quote",
            ),
        ] {
            let earlier_citation = citation(first, 25_000_000_000, 30_000_000_000);
            let current_citation = citation(second, 56_000_000_000, 60_000_000_000);
            let source = LedgerReceipt {
                quote: format!("{earlier} … {current}"),
                speaker: None,
                t_ms: 25_000,
                citations: vec![earlier_citation.clone(), current_citation],
            };
            let other = LedgerReceipt {
                quote: format!("{earlier} … {returned}"),
                speaker: Some("Jordan".to_owned()),
                t_ms: 25_000,
                citations: vec![
                    earlier_citation,
                    citation(returning, 75_000_000_000, 80_000_000_000),
                ],
            };
            let mut subject = ledger(vec![
                LedgerThread {
                    topic: current.to_owned(),
                    state: LedgerThreadState::Action,
                    substantive: true,
                    receipt: source.clone(),
                    owner: None,
                },
                LedgerThread {
                    topic: other_topic.to_owned(),
                    state: LedgerThreadState::Closed,
                    substantive: true,
                    receipt: other,
                    owner: None,
                },
            ]);
            subject.commitments.push(LedgerCommitment {
                who: "Casey".to_owned(),
                what: current.to_owned(),
                firmness: LedgerFirmness::Firm,
                receipt: source.clone(),
            });
            let lines = [
                (first, earlier, jordan),
                (second, current, casey),
                (returning, returned, jordan),
            ]
            .into_iter()
            .map(|(id, text, speaker)| {
                (
                    id,
                    SpokenLine {
                        speaker,
                        folded: fold(text),
                    },
                )
            })
            .collect();
            attribute_receipts(
                &mut subject,
                &lines,
                &HashMap::from([(jordan, "Jordan".to_owned()), (casey, "Casey".to_owned())]),
            );
            assert_eq!(
                subject.commitments[0].receipt.quote, source.quote,
                "{earlier}"
            );
            let mut expected = source;
            expected.t_ms = 56_000;
            expected.citations.swap(0, 1);
            assert_eq!(subject.commitments[0].receipt, expected, "{earlier}");
            assert_eq!(subject.threads[0].receipt, expected, "{earlier}");
        }
    }

    #[test]
    fn a_receipt_copied_from_the_transcript_verifies_through_smart_punctuation() {
        let haystack = fold_haystack([TRANSCRIPT].into_iter());
        // Curly apostrophe, an em dash for a spaced hyphen, and a run of
        // whitespace: none of them change what was said.
        assert!(quote_is_verbatim(
            "I\u{2019}ve got a bunch of I think low\u{2014}level updates",
            &haystack
        ));
        assert!(quote_is_verbatim(
            "We never actually said which tier   the trial converts into.",
            &haystack
        ));
    }

    #[test]
    fn a_tidied_quote_is_not_verbatim() {
        let haystack = fold_haystack([TRANSCRIPT].into_iter());
        // The disfluency was smoothed away. This is the failure the check
        // exists for: it reads well and misrepresents what was said.
        assert!(!quote_is_verbatim(
            "I've got a bunch of low-level updates for the task improvement stuff",
            &haystack
        ));
        assert!(!quote_is_verbatim("", &haystack));
    }

    #[test]
    fn an_elided_receipt_needs_both_fragments_in_the_source() {
        let haystack = fold_haystack([TRANSCRIPT].into_iter());
        assert!(quote_is_verbatim(
            "I've got a bunch of I think low-level updates\u{2026}I'll draft the tier comparison by Friday.",
            &haystack
        ));
        assert!(!quote_is_verbatim(
            "I've got a bunch of I think low-level updates\u{2026}I'll draft the pricing deck by Friday.",
            &haystack
        ));
    }

    #[test]
    fn degrading_removes_the_invented_claim_and_counts_it() {
        let haystack = fold_haystack([TRANSCRIPT].into_iter());
        let mut subject = ledger(vec![
            thread(
                "We never actually said which tier the trial converts into.",
                LedgerThreadState::Open,
            ),
            thread("We agreed to ship annual first.", LedgerThreadState::Agreed),
        ]);
        subject.commitments.push(LedgerCommitment {
            who: "Amir".to_string(),
            what: "Draft the tier comparison".to_string(),
            firmness: LedgerFirmness::Firm,
            receipt: receipt(
                "I'll draft the tier comparison by Friday.",
                TranscriptSegmentId::new(),
            ),
        });

        assert_eq!(unverified_receipts(&subject, &haystack), 1);
        degrade_unverified(&mut subject, &haystack);

        assert_eq!(subject.threads.len(), 1);
        assert_eq!(subject.commitments.len(), 1);
        assert_eq!(
            subject.receipts,
            LedgerReceiptState::Degraded {
                dropped_threads: 1,
                dropped_commitments: 0,
            }
        );
        assert_eq!(subject.caveats.len(), 1);
        assert_eq!(unverified_receipts(&subject, &haystack), 0);
    }

    fn measured() -> (
        MeetingTalkMetrics,
        Vec<Turn>,
        HashMap<SpeakerId, String>,
        HashMap<TranscriptSegmentId, SpeakerId>,
    ) {
        let dana = SpeakerId::new();
        let amir = SpeakerId::new();
        let segment_id = TranscriptSegmentId::new();
        let segments = vec![
            AnalyticsSegment {
                segment_id,
                speaker_id: dana,
                start_offset_ns: 0,
                end_offset_ns: 20_000_000_000,
                text: "We never actually said which tier the trial converts into.".to_string(),
            },
            AnalyticsSegment {
                segment_id: TranscriptSegmentId::new(),
                speaker_id: amir,
                start_offset_ns: 30_000_000_000,
                end_offset_ns: 40_000_000_000,
                text: "I'll draft the tier comparison by Friday.".to_string(),
            },
        ];
        let talk = talk_metrics(&segments);
        let turns = crate::meeting::analytics::merge_turns(&segments);
        let names = HashMap::from([
            (dana, "Dana Whitfield".to_string()),
            (amir, "Amir Haddad".to_string()),
        ]);
        let segment_speakers = segments
            .iter()
            .map(|segment| (segment.segment_id, segment.speaker_id))
            .collect();
        (talk, turns, names, segment_speakers)
    }

    #[test]
    fn airtime_reaches_the_page_as_the_metrics_measured_it() {
        let (talk, turns, names, segment_speakers) = measured();
        let subject = ledger(vec![thread(
            "We never actually said which tier the trial converts into.",
            LedgerThreadState::Open,
        )]);
        let page = build_page(LedgerPageInput {
            title: "Weekly sync",
            kind: "General",
            date: Some("2026-08-29".to_string()),
            duration_ns: 60_000_000_000,
            ledger: &subject,
            talk: &talk,
            turns: &turns,
            speaker_names: &names,
            segment_speakers: &segment_speakers,
        });

        // Shares are copied, not recomputed: the page cannot drift from the
        // strip inside the app.
        for (index, share) in talk.speakers.iter().enumerate() {
            assert_eq!(page.talk_share[index].share_permille, share.share_permille);
            assert_eq!(page.talk_share[index].turn_count, share.turn_count);
        }
        // And every metric turn is on the page exactly once.
        assert_eq!(
            page.turns.len(),
            usize::from(u8::try_from(talk.turn_count).unwrap())
        );
        for (index, _) in talk.speakers.iter().enumerate() {
            let speaker_index = i32::try_from(index).unwrap();
            let counted = page
                .turns
                .iter()
                .filter(|turn| turn.0 == speaker_index)
                .count();
            assert_eq!(
                counted,
                usize::from(u8::try_from(talk.speakers[index].turn_count).unwrap())
            );
        }
    }

    #[test]
    fn a_receipt_cannot_close_the_data_block() {
        let (talk, turns, names, segment_speakers) = measured();
        let mut subject = ledger(vec![thread(
            "We never actually said which tier the trial converts into.",
            LedgerThreadState::Open,
        )]);
        subject.headline = "Ends with </script><script>alert(1)</script>".to_string();
        let page = build_page(LedgerPageInput {
            title: "Weekly sync",
            kind: "General",
            date: None,
            duration_ns: 60_000_000_000,
            ledger: &subject,
            talk: &talk,
            turns: &turns,
            speaker_names: &names,
            segment_speakers: &segment_speakers,
        });
        let html = render_html(&page).expect("rendered page");
        let block = html
            .split_once(JSON_OPEN)
            .expect("data block")
            .1
            .split_once(JSON_CLOSE)
            .expect("closing tag")
            .0;
        assert!(!block.contains("</script"));
        assert!(serde_json::from_str::<serde_json::Value>(block.trim()).is_ok());
    }

    #[test]
    fn an_unresolved_thread_is_listed_by_its_label_or_by_its_moment() {
        let mut subject = ledger(vec![thread(
            "We never actually said which tier the trial converts into.",
            LedgerThreadState::Unanswered,
        )]);
        assert_eq!(unlisted_unresolved(&subject), 1);
        // Worded nothing like the thread, and cited somewhere else: not it.
        subject.open_loops.push(LedgerOpenLoop {
            question: "Who owns the audit log?".to_string(),
            instead: "Nobody answered.".to_string(),
            at_ms: 40_000,
            citations: Vec::new(),
        });
        assert_eq!(unlisted_unresolved(&subject), 1);
        // Worded nothing like the thread, but cited at its moment: upstream
        // counts that as the same question, and so does this.
        subject.open_loops.push(LedgerOpenLoop {
            question: "Does the trial land people on team?".to_string(),
            instead: "The discount got answered instead.".to_string(),
            at_ms: 252_000,
            citations: Vec::new(),
        });
        assert_eq!(unlisted_unresolved(&subject), 0);
        // And the label's head on its own is enough.
        subject.open_loops.truncate(1);
        subject.open_loops.push(LedgerOpenLoop {
            question: "Which tier does the trial convert into?".to_string(),
            instead: "Pricing tiers never came back up.".to_string(),
            at_ms: 40_000,
            citations: Vec::new(),
        });
        assert_eq!(unlisted_unresolved(&subject), 0);
    }

    #[test]
    fn renders_a_standalone_page_whose_only_speech_is_its_receipts() {
        let dana = SpeakerId::new();
        let amir = SpeakerId::new();
        let updates = TranscriptSegmentId::new();
        let tiers = TranscriptSegmentId::new();
        let admin = TranscriptSegmentId::new();
        let comparison = TranscriptSegmentId::new();
        let segments = vec![
            AnalyticsSegment {
                segment_id: updates,
                speaker_id: dana,
                start_offset_ns: 0,
                end_offset_ns: 20_000_000_000,
                text: "I've got a bunch of I think low-level updates for the first the tasks improvement stuff.".to_string(),
            },
            AnalyticsSegment {
                segment_id: tiers,
                speaker_id: amir,
                start_offset_ns: 22_000_000_000,
                end_offset_ns: 95_000_000_000,
                text: "We never actually said which tier the trial converts into.".to_string(),
            },
            // Never quoted, and full of words nothing else on the page uses:
            // if any of them reach the file, the transcript leaked.
            AnalyticsSegment {
                segment_id: admin,
                speaker_id: dana,
                start_offset_ns: 100_000_000_000,
                end_offset_ns: 140_000_000_000,
                text: "The aubergine sticker budget and the quarterly rebate spreadsheet both need owners.".to_string(),
            },
            AnalyticsSegment {
                segment_id: comparison,
                speaker_id: amir,
                start_offset_ns: 150_000_000_000,
                end_offset_ns: 180_000_000_000,
                text: "I'll draft the tier comparison by Friday.".to_string(),
            },
        ];
        let transcript: Vec<&str> = segments
            .iter()
            .map(|segment| segment.text.as_str())
            .collect();
        let haystack = fold_haystack(transcript.iter().copied());

        let cite = |segment_id, start_ns: u64, end_ns: u64| LedgerReceipt {
            quote: segments
                .iter()
                .find(|segment| segment.segment_id == segment_id)
                .expect("fixture segment")
                .text
                .clone(),
            speaker: None,
            t_ms: start_ns / 1_000_000,
            citations: vec![citation(segment_id, start_ns, end_ns)],
        };
        let subject = MeetingLedger {
            headline: "Pricing came back at the end and nobody closed it.".to_string(),
            threads: vec![
                LedgerThread {
                    topic: "Low-level updates".to_string(),
                    state: LedgerThreadState::Closed,
                    substantive: false,
                    receipt: cite(updates, 0, 20_000_000_000),
                    owner: None,
                },
                LedgerThread {
                    topic: "Pricing tiers".to_string(),
                    state: LedgerThreadState::Unanswered,
                    substantive: true,
                    receipt: cite(tiers, 22_000_000_000, 95_000_000_000),
                    owner: None,
                },
                LedgerThread {
                    topic: "Tier comparison".to_string(),
                    state: LedgerThreadState::Action,
                    substantive: true,
                    receipt: cite(comparison, 150_000_000_000, 180_000_000_000),
                    owner: Some("Amir".to_string()),
                },
            ],
            open_loops: vec![LedgerOpenLoop {
                question: "Which pricing tiers does the trial convert into?".to_string(),
                instead: "The discount question got answered instead.".to_string(),
                at_ms: 22_000,
                citations: vec![citation(tiers, 22_000_000_000, 95_000_000_000)],
            }],
            commitments: vec![LedgerCommitment {
                who: "Amir".to_string(),
                what: "Draft the tier comparison".to_string(),
                firmness: LedgerFirmness::Firm,
                receipt: cite(comparison, 150_000_000_000, 180_000_000_000),
            }],
            stances: vec![LedgerStance {
                from: "Amir".to_string(),
                to: Some("Dana".to_string()),
                what: "Ship the annual plan first".to_string(),
                note: Some("Taken up without pushback.".to_string()),
                at_ms: 150_000,
                citations: vec![citation(comparison, 150_000_000_000, 180_000_000_000)],
            }],
            caveats: vec![
                "Speaker labels came from diarization, not from names anyone said.".to_string(),
            ],
            receipts: LedgerReceiptState::Verified,
        };
        assert_eq!(unverified_receipts(&subject, &haystack), 0);

        let talk = talk_metrics(&segments);
        let turns = crate::meeting::analytics::merge_turns(&segments);
        let names = HashMap::from([
            (dana, "Dana Whitfield".to_string()),
            (amir, "Amir Haddad".to_string()),
        ]);
        let segment_speakers: HashMap<TranscriptSegmentId, SpeakerId> = segments
            .iter()
            .map(|segment| (segment.segment_id, segment.speaker_id))
            .collect();
        let page = build_page(LedgerPageInput {
            title: "Where did we land?",
            kind: "Meeting",
            date: Some("2026-08-29".to_string()),
            duration_ns: 200_000_000_000,
            ledger: &subject,
            talk: &talk,
            turns: &turns,
            speaker_names: &names,
            segment_speakers: &segment_speakers,
        });
        let html = render_html(&page).expect("rendered page");
        // The rendered page passes the exported page's structural checker.
        assert_eq!(check(&subject, &page, &haystack), Vec::new());

        // 1. The data block is there and it is JSON.
        let block = html
            .split_once(JSON_OPEN)
            .expect("data block")
            .1
            .split_once(JSON_CLOSE)
            .expect("closing tag")
            .0;
        let data: serde_json::Value =
            serde_json::from_str(block.trim()).expect("data block parses");

        // 2. Every turn is three integers. Word counts, never words.
        let rendered_turns = data["turns"].as_array().expect("turns");
        assert_eq!(rendered_turns.len(), turns.len());
        for turn in rendered_turns {
            let triple = turn.as_array().expect("turn triple");
            assert_eq!(triple.len(), 3);
            assert!(triple.iter().all(|value| value.is_i64() || value.is_u64()));
        }

        // 3. Every receipt on the page is in the transcript.
        for topic in data["topics"].as_array().expect("topics") {
            let quote = topic["quote"].as_str().expect("quote");
            assert!(
                quote_is_verbatim(quote, &haystack),
                "receipt not verbatim: {quote}"
            );
        }

        // 4. Nothing else said in this meeting reached the file. A word is
        //    leaked speech when it was spoken, is in no receipt, and is not
        //    already part of the empty template's own prose.
        let words = |text: &str| -> std::collections::BTreeSet<String> {
            fold(text)
                .split(|character: char| !character.is_alphanumeric())
                .filter(|word| word.len() > 2)
                .map(str::to_string)
                .collect()
        };
        let receipt_words = words(
            &subject
                .threads
                .iter()
                .map(|thread| thread.receipt.quote.as_str())
                .chain(
                    subject
                        .commitments
                        .iter()
                        .map(|commitment| commitment.receipt.quote.as_str()),
                )
                .collect::<Vec<_>>()
                .join(" "),
        );
        let template_words = words(TEMPLATE);
        let rendered_words = words(&html);
        let leaked: Vec<String> = words(&transcript.join(" "))
            .into_iter()
            .filter(|word| !receipt_words.contains(word))
            .filter(|word| !template_words.contains(word))
            .filter(|word| rendered_words.contains(word))
            .collect();
        assert!(leaked.is_empty(), "transcript words leaked: {leaked:?}");
        // And the check has teeth: the unquoted segment's words exist to be
        // caught, so a page that embedded the transcript would fail above.
        assert!(words("aubergine quarterly rebate spreadsheet")
            .iter()
            .all(|word| !rendered_words.contains(word)));
    }
}
