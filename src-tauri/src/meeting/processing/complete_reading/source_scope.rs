use super::{
    normalized_words, ArtifactCitation, CitationKind, MeetingEvidence, RawArtifactOutput,
    RawCitedText, RawLedgerOutput, Rejection, ReplyRule, TranscriptSegmentId,
};
use indexmap::IndexSet;
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};
use std::{
    borrow::Cow,
    cell::{OnceCell, RefCell},
    collections::{BTreeMap, HashMap},
    fmt,
    ops::Range,
};

/// Read-only indexes of the transcript actually sent to the two readings.
pub(in crate::meeting::processing) struct ReadingSources<'a> {
    pub(in crate::meeting::processing) evidence: &'a [MeetingEvidence],
    indexes: HashMap<TranscriptSegmentId, usize>,
    valid_ids: bool,
    citations: Result<BTreeMap<&'a str, ArtifactCitation>, ()>,
    words: OnceCell<Vec<Vec<String>>>,
}

impl<'a> ReadingSources<'a> {
    pub(in crate::meeting::processing) fn new(evidence: &'a [MeetingEvidence]) -> Self {
        let mut indexes = HashMap::with_capacity(evidence.len());
        let mut citations = BTreeMap::new();
        let mut valid_ids = true;
        let mut valid_citations = true;
        for (position, item) in evidence.iter().enumerate() {
            let citation = &item.citation;
            let source = match (citation.kind, citation.start_offset_ns, citation.end_offset_ns) {
                (CitationKind::Transcript, Some(start), Some(end)) => Some((start, end)),
                _ => None,
            };
            let Ok(id) = uuid::Uuid::parse_str(&citation.entity_id) else {
                valid_ids = false;
                valid_citations &= source.is_none();
                continue;
            };
            let segment_id = TranscriptSegmentId::from_uuid(id);
            indexes.insert(segment_id, position);
            if let Some((start_offset_ns, end_offset_ns)) = source {
                citations.insert(
                    citation.entity_id.as_str(),
                    ArtifactCitation {
                        segment_id,
                        start_offset_ns,
                        end_offset_ns,
                    },
                );
            }
        }
        Self {
            evidence,
            indexes,
            valid_ids,
            citations: valid_citations.then_some(citations).ok_or(()),
            words: OnceCell::new(),
        }
    }

    pub(in crate::meeting::processing) fn citations(
        &self,
    ) -> Result<&BTreeMap<&'a str, ArtifactCitation>, ()> {
        self.citations.as_ref().map_err(|()| ())
    }

    pub(in crate::meeting::processing) fn words(&self) -> &[Vec<String>] {
        self.words.get_or_init(|| {
            self.evidence
                .iter()
                .map(|item| normalized_words(&item.text))
                .collect()
        })
    }

    pub(in crate::meeting::processing) fn release_notes_words(&mut self) {
        drop(self.words.take());
    }

    pub(in crate::meeting::processing) fn position(&self, id: TranscriptSegmentId) -> Option<usize> {
        self.indexes.get(&id).copied()
    }
}

pub(in crate::meeting::processing) struct SourceScope<'a> {
    pub(in crate::meeting::processing) sources: &'a ReadingSources<'a>,
    groups: RefCell<IndexSet<Vec<usize>>>,
}

impl<'a> SourceScope<'a> {
    pub(super) fn new(sources: &'a ReadingSources<'a>) -> Result<Self, ()> {
        if !sources.valid_ids {
            return Err(());
        }
        Ok(Self {
            sources,
            groups: RefCell::new(IndexSet::new()),
        })
    }

    pub(super) fn evidence(&self) -> &'a [MeetingEvidence] {
        self.sources.evidence
    }

    pub(super) fn raw_run_end(&self, start: usize, speakers: &HashMap<String, &str>) -> usize {
        let first = &self.evidence()[start];
        let speaker = |item: &MeetingEvidence| speakers.get(&item.citation.entity_id);
        let mut end = start + 1;
        while let Some(next) = self.evidence().get(end) {
            if first.text != next.text
                || first.citation.kind != next.citation.kind
                || first.citation.session_id != next.citation.session_id
                || speaker(first) != speaker(next)
            {
                break;
            }
            end += 1;
        }
        end
    }

    pub(super) fn raw_source(
        &self,
        range: Range<usize>,
        ledger: bool,
    ) -> (Cow<'_, str>, Option<SourceOccurrences<'_, 'a>>) {
        if range.len() == 1 {
            return (
                Cow::Borrowed(&self.evidence()[range.start].citation.entity_id),
                None,
            );
        }
        let label = SourceLabel(self.group_index(range.clone().collect()) + 1).to_string();
        (
            Cow::Owned(label),
            Some(SourceOccurrences {
                scope: self,
                range,
                ledger,
            }),
        )
    }

    fn reference_index(&self, reference: &str) -> Result<usize, ()> {
        if reference.starts_with('S') {
            reference_index(reference)
        } else {
            self.sources
                .position(reference.source_id(self.sources)?)
                .ok_or(())
        }
    }

    fn source_index<T: SourceIdentity>(&self, source: &T) -> Result<usize, ()> {
        self.sources
            .position(source.source_id(self.sources)?)
            .ok_or(())
    }

    pub(super) fn extend_sources<T: SourceIdentity>(
        &self,
        sources: &[T],
        indexes: &mut IndexSet<usize>,
    ) -> Result<(), ()> {
        for source in sources {
            indexes.insert(self.source_index(source)?);
        }
        Ok(())
    }

    fn group_index(&self, mut indexes: Vec<usize>) -> usize {
        indexes.sort_unstable();
        indexes.dedup();
        if indexes.len() == 1 {
            indexes[0]
        } else {
            let (group, _) = self.groups.borrow_mut().insert_full(indexes);
            self.evidence().len() + group
        }
    }

    pub(super) fn restore_ids(&self, ids: &mut Vec<String>) -> Result<(), ()> {
        let groups = self.groups.borrow();
        let expanded_len = ids.iter().try_fold(0usize, |total, id| {
            let index = self.reference_index(id)?;
            let count = if index < self.evidence().len() {
                1
            } else {
                groups
                    .get_index(index - self.evidence().len())
                    .ok_or(())?
                    .len()
            };
            total.checked_add(count).ok_or(())
        })?;
        if expanded_len == ids.len() {
            for id in ids {
                let source = self.evidence().get(self.reference_index(id)?).ok_or(())?;
                id.clone_from(&source.citation.entity_id);
            }
            return Ok(());
        }
        let mut expanded = Vec::with_capacity(expanded_len);
        for id in ids.iter() {
            let index = self.reference_index(id)?;
            if index < self.evidence().len() {
                expanded.push(self.evidence()[index].citation.entity_id.clone());
            } else {
                for source in groups.get_index(index - self.evidence().len()).ok_or(())? {
                    expanded.push(self.evidence()[*source].citation.entity_id.clone());
                }
            }
        }
        *ids = expanded;
        Ok(())
    }

    fn restore_cited(
        &self,
        value: &mut RawCitedText,
        field: &'static str,
    ) -> Result<(), Rejection> {
        self.restore_field(&mut value.citations, field)
    }

    fn restore_field(&self, ids: &mut Vec<String>, field: &'static str) -> Result<(), Rejection> {
        self.restore_ids(ids)
            .map_err(|()| ReplyRule::UnknownCitation.on(field))
    }

    pub(super) fn restore_notes(&self, output: &mut RawArtifactOutput) -> Result<(), Rejection> {
        for (field, values) in [
            ("summary", &mut output.summary),
            ("decisions", &mut output.decisions),
            ("key_questions", &mut output.key_questions),
            ("risks", &mut output.risks),
        ] {
            for cited in values {
                self.restore_cited(cited, field)?;
            }
        }
        for topic in &mut output.outline {
            self.restore_cited(&mut topic.title, "outline.title")?;
            if let Some(detail) = &mut topic.detail {
                self.restore_cited(detail, "outline.detail")?;
            }
        }
        for action in &mut output.action_items {
            self.restore_cited(&mut action.text, "action_items.text")?;
        }
        self.restore_cited(&mut output.follow_up_draft, "follow_up_draft")
    }

    pub(in crate::meeting::processing) fn restore_ledger(
        &self,
        output: &mut RawLedgerOutput,
    ) -> Result<(), Rejection> {
        for thread in &mut output.threads {
            self.restore_field(&mut thread.receipt.citations, "threads.receipt")?;
        }
        for open_loop in &mut output.open_loops {
            self.restore_field(&mut open_loop.citations, "open_loops")?;
        }
        for commitment in &mut output.commitments {
            self.restore_field(&mut commitment.receipt.citations, "commitments.receipt")?;
        }
        for stance in &mut output.stances {
            self.restore_field(&mut stance.citations, "stances")?;
        }
        Ok(())
    }
}

pub(super) struct SourceOccurrences<'scope, 'source> {
    scope: &'scope SourceScope<'source>,
    range: Range<usize>,
    ledger: bool,
}

#[derive(Serialize)]
struct RegularOccurrences {
    first_source: usize,
    count: usize,
    start_offset_ns: u64,
    end_offset_ns: u64,
    step_ns: u64,
}

impl SourceOccurrences<'_, '_> {
    fn regular_timing(&self) -> Option<RegularOccurrences> {
        let first = &self.scope.evidence()[self.range.start].citation;
        let second = &self.scope.evidence()[self.range.start + 1].citation;
        let start_offset_ns = first.start_offset_ns?;
        let end_offset_ns = first.end_offset_ns?;
        let step_ns = second.start_offset_ns?.checked_sub(start_offset_ns)?;
        let regular = self.range.clone().enumerate().all(|(offset, index)| {
            let Some(delta) = u64::try_from(offset)
                .ok()
                .and_then(|offset| step_ns.checked_mul(offset))
            else {
                return false;
            };
            let citation = &self.scope.evidence()[index].citation;
            citation.start_offset_ns == start_offset_ns.checked_add(delta)
                && citation.end_offset_ns == end_offset_ns.checked_add(delta)
        });
        regular.then_some(RegularOccurrences {
            first_source: self.range.start,
            count: self.range.len(),
            start_offset_ns,
            end_offset_ns,
            step_ns,
        })
    }
}

impl Serialize for SourceOccurrences<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some(regular) = self.regular_timing() {
            return regular.serialize(serializer);
        }
        struct Occurrence<'a> {
            item: &'a MeetingEvidence,
            ledger: bool,
        }
        impl Serialize for Occurrence<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry(
                    if self.ledger {
                        "segment_uuid"
                    } else {
                        "entity_id"
                    },
                    &self.item.citation.entity_id,
                )?;
                map.serialize_entry("start_offset_ns", &self.item.citation.start_offset_ns)?;
                map.serialize_entry("end_offset_ns", &self.item.citation.end_offset_ns)?;
                map.end()
            }
        }
        let mut sequence = serializer.serialize_seq(Some(self.range.len()))?;
        for index in self.range.clone() {
            sequence.serialize_element(&Occurrence {
                item: &self.scope.evidence()[index],
                ledger: self.ledger,
            })?;
        }
        sequence.end()
    }
}

fn reference_index(reference: &str) -> Result<usize, ()> {
    reference
        .strip_prefix('S')
        .and_then(|index| index.parse::<usize>().ok())
        .and_then(|index| index.checked_sub(1))
        .ok_or(())
}

struct SourceLabel(usize);

impl fmt::Display for SourceLabel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "S{}", self.0)
    }
}

impl Serialize for SourceLabel {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

pub(super) trait SourceIdentity {
    fn source_id(&self, sources: &ReadingSources<'_>) -> Result<TranscriptSegmentId, ()>;
}

impl SourceIdentity for ArtifactCitation {
    fn source_id(&self, _: &ReadingSources<'_>) -> Result<TranscriptSegmentId, ()> {
        Ok(self.segment_id)
    }
}

impl SourceIdentity for str {
    fn source_id(&self, sources: &ReadingSources<'_>) -> Result<TranscriptSegmentId, ()> {
        if let Some(citation) = sources.citations()?.get(self) {
            return Ok(citation.segment_id);
        }
        uuid::Uuid::parse_str(self)
            .map(TranscriptSegmentId::from_uuid)
            .map_err(|_| ())
    }
}

impl SourceIdentity for String {
    fn source_id(&self, sources: &ReadingSources<'_>) -> Result<TranscriptSegmentId, ()> {
        self.as_str().source_id(sources)
    }
}

pub(super) struct SourceIndexes<'a, 'source>(
    pub(super) &'a SourceScope<'source>,
    pub(super) &'a IndexSet<usize>,
);

impl Serialize for SourceIndexes<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let index = match self.1.len() {
            0 => return serializer.collect_seq(std::iter::empty::<SourceLabel>()),
            1 => self.1[0],
            _ => self.0.group_index(self.1.iter().copied().collect()),
        };
        let mut sequence = serializer.serialize_seq(Some(1))?;
        sequence.serialize_element(&SourceLabel(index + 1))?;
        sequence.end()
    }
}
