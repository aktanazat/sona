mod artifacts;

use self::artifacts::{
    all_open_loops_in, confirmed_totals_in, document_summaries_in, facts_for_person_in,
    meeting_summary_in, person_meeting_headline_from_json, talk_share_average_in, PersonFacts,
};
use super::contact_cards::contact_card_in;
use super::{
    all_people_in, normalized_email, people_revision_in, person_by_id_in, person_from_row,
    SCHEMA_VERSION,
};
use crate::meeting::detection::machine::{CalendarAttendee, CalendarEventSummary};
use crate::meeting::loop_types::MeetingLoopDirection;
use crate::meeting::people_types::{
    organization_slug, CompaniesListResult, CompanySummary, MeetingPeopleContextResult,
    MeetingPersonContextRow, OpenLoopsInboxResult, OrganizationDetail, OrganizationDetailResult,
    PeopleListResult, Person, PersonBriefingLastMeeting, PersonBriefingRow, PersonCommitment,
    PersonContextResult, PersonDetail, PersonDetailResult, PersonId, PersonLinkConfidence,
    PersonLinkSource, PersonListEntry, PersonListLastMeeting, PersonMeetingLink, PersonOpenLoop,
};
use crate::meeting::store::heard_plans::plans_without_record_in;
use crate::meeting::store::workflows::{
    successful_workflow_sessions_in, workflow_succeeded_for_calendar_event_in,
};
use crate::meeting::store::{MeetingStore, StoreError, READABLE_ARTIFACT_CONTENT};
use crate::meeting::types::MeetingSessionId;
use crate::meeting::workflow_types::WorkflowId;
use rusqlite::{Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

impl MeetingStore {
    /// Membership after the transcript writer's last attribution pass.
    pub(crate) fn linked_person_ids(
        &self,
        session_id: MeetingSessionId,
    ) -> Result<Vec<String>, StoreError> {
        let conn = self.reader()?;
        let mut statement = conn.prepare_cached(
            "SELECT DISTINCT person_id FROM meeting_person_links WHERE meeting_id = ?1 ORDER BY person_id",
        )?;
        let ids = statement
            .query_map([session_id.uuid().to_string()], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(ids)
    }

    pub(crate) fn people_list(&self) -> Result<PeopleListResult, StoreError> {
        self.people_list_without(&HashSet::new())
    }

    /// The people list for a reader the `hidden` meetings are kept from: they
    /// count toward nobody and are nobody's last meeting.
    pub(crate) fn people_list_without(
        &self,
        hidden: &HashSet<MeetingSessionId>,
    ) -> Result<PeopleListResult, StoreError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let result = people_list_in(&transaction, hidden)?;
        transaction.commit()?;
        Ok(result)
    }

    pub(crate) fn person_detail(
        &self,
        person_id: PersonId,
    ) -> Result<PersonDetailResult, StoreError> {
        self.person_detail_without(person_id, &HashSet::new())
    }

    /// A person's page for a reader the `hidden` meetings are kept from: their
    /// links, loops and totals are left out.
    pub(crate) fn person_detail_without(
        &self,
        person_id: PersonId,
        hidden: &HashSet<MeetingSessionId>,
    ) -> Result<PersonDetailResult, StoreError> {
        let user_name = self.user_name();
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let result = person_detail_in(&transaction, person_id, hidden, user_name.as_deref())?;
        transaction.commit()?;
        Ok(result)
    }

    /// When the corpus's first meeting outside `hidden` began, or none when it
    /// holds no such meeting: before it, Sona was not recording, so no week
    /// there has a count of its own.
    pub(crate) fn earliest_meeting_utc_ms(
        &self,
        hidden: &HashSet<MeetingSessionId>,
    ) -> Result<Option<i64>, StoreError> {
        let connection = self.connection()?;
        Ok(connection.query_row(
            "SELECT MIN(COALESCE(started_at_utc_ms, created_at_utc_ms)) FROM meeting_sessions
              WHERE id NOT IN (SELECT value FROM json_each(?1))",
            [hidden_json(hidden)],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn person_context(
        &self,
        person_ids: &[PersonId],
    ) -> Result<PersonContextResult, StoreError> {
        let user_name = self.user_name();
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let result = context_for_ids_in(&transaction, person_ids, user_name.as_deref())?;
        transaction.commit()?;
        Ok(result)
    }

    pub(crate) fn meeting_people_context(
        &self,
        meeting_id: MeetingSessionId,
    ) -> Result<MeetingPeopleContextResult, StoreError> {
        self.meeting_people_context_without(meeting_id, &HashSet::new())
    }

    /// The people in a meeting for a reader the `hidden` meetings are kept
    /// from: they count among nobody's earlier meetings, and none is anyone's
    /// last meeting or the source of an open item.
    pub(crate) fn meeting_people_context_without(
        &self,
        meeting_id: MeetingSessionId,
        hidden: &HashSet<MeetingSessionId>,
    ) -> Result<MeetingPeopleContextResult, StoreError> {
        let user_name = self.user_name();
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let result =
            meeting_people_context_in(&transaction, meeting_id, hidden, user_name.as_deref())?;
        transaction.commit()?;
        Ok(result)
    }

    pub(crate) fn open_loops_inbox(
        &self,
        limit: usize,
    ) -> Result<OpenLoopsInboxResult, StoreError> {
        let user_name = self.user_name();
        let mut connection = self.reader()?;
        let transaction = connection.transaction()?;
        let revision = people_revision_in(&transaction)?;
        let eligible = successful_workflow_sessions_in(&transaction, WorkflowId::Continuity)?;
        let entries = if eligible.is_empty() || limit == 0 {
            Vec::new()
        } else {
            all_open_loops_in(&transaction, user_name.as_deref())?
                .into_iter()
                .filter(|entry| eligible.contains(&entry.meeting_id))
                .take(limit)
                .collect()
        };
        let result = OpenLoopsInboxResult {
            schema_version: SCHEMA_VERSION,
            revision,
            entries,
        };
        transaction.commit()?;
        Ok(result)
    }

    pub(crate) fn calendar_person_context(
        &self,
        event: &CalendarEventSummary,
    ) -> Result<PersonContextResult, StoreError> {
        let user_name = self.user_name();
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let result = if workflow_succeeded_for_calendar_event_in(&transaction, &event.event_key)? {
            calendar_context_in(&transaction, &event.attendees, user_name.as_deref())?
        } else {
            PersonContextResult {
                schema_version: SCHEMA_VERSION,
                revision: people_revision_in(&transaction)?,
                rows: Vec::new(),
            }
        };
        transaction.commit()?;
        Ok(result)
    }

    /// Which of these calendar addresses Sona already knows a person by.
    ///
    /// Keyed by the normalized address rather than by person, because the
    /// caller holds attendees and needs to answer "is this chip a link?" one
    /// attendee at a time. Addresses nobody is known by are simply absent, so
    /// an unlinked attendee is a missing key rather than a null.
    ///
    /// Unlike `calendar_person_context` this is not gated on the briefing
    /// workflow: a name that is already a person page is a fact about the
    /// address book, not an inference drawn from the meeting, and hiding the
    /// link until a workflow has run would make the same chip navigable on one
    /// row and dead on the next.
    pub(crate) fn person_ids_for_calendar_emails(
        &self,
        emails: &[String],
    ) -> Result<HashMap<String, PersonId>, StoreError> {
        let connection = self.reader()?;
        let wanted = emails
            .iter()
            .map(|email| normalized_email(email))
            .collect::<HashSet<_>>();
        if wanted.is_empty() {
            return Ok(HashMap::new());
        }
        let mut links = HashMap::new();
        for person in all_people_in(&connection)? {
            for email in &person.calendar_emails {
                let email = normalized_email(email);
                if wanted.contains(&email) {
                    links.insert(email, person.id);
                }
            }
        }
        Ok(links)
    }

    /// Cached organizations for the requested people; unknown and public-mail
    /// domains are absent.
    pub(crate) fn organizations_for_person_ids(
        &self,
        person_ids: &[PersonId],
    ) -> Result<HashMap<PersonId, String>, StoreError> {
        if person_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT organization
               FROM persons
              WHERE id = ?1 AND organization IS NOT NULL",
        )?;
        let mut organizations = HashMap::with_capacity(person_ids.len());
        for person_id in person_ids {
            let organization = statement
                .query_row([person_id.uuid().to_string()], |row| row.get(0))
                .optional()?;
            if let Some(organization) = organization {
                organizations.insert(*person_id, organization);
            }
        }
        Ok(organizations)
    }

    /// One organization page: its people, and what they collectively left open.
    ///
    /// `slug` is matched through [`organization_slug`] on both sides, so the
    /// label a person's header shows resolves here as readily as the slug a
    /// `sona://organization/<slug>` link carries. A slug nobody carries is
    /// [`StoreError::NotFound`] rather than an empty page: an organization
    /// exists only as the people on it.
    pub(crate) fn organization_detail(
        &self,
        slug: &str,
    ) -> Result<OrganizationDetailResult, StoreError> {
        self.organization_detail_without(slug, &HashSet::new())
    }

    /// An organization's page for a reader the `hidden` meetings are kept
    /// from: they are not among its meetings and their loops are left out.
    pub(crate) fn organization_detail_without(
        &self,
        slug: &str,
        hidden: &HashSet<MeetingSessionId>,
    ) -> Result<OrganizationDetailResult, StoreError> {
        let user_name = self.user_name();
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let result = organization_detail_in(&transaction, slug, hidden, user_name.as_deref())?;
        transaction.commit()?;
        Ok(result)
    }

    /// Every organization its people carry, with the counts its page shows.
    pub(crate) fn companies_list(&self) -> Result<CompaniesListResult, StoreError> {
        self.companies_list_without(&HashSet::new())
    }

    /// The companies list for a reader the `hidden` meetings are kept from.
    pub(crate) fn companies_list_without(
        &self,
        hidden: &HashSet<MeetingSessionId>,
    ) -> Result<CompaniesListResult, StoreError> {
        let user_name = self.user_name();
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let result = companies_list_in(&transaction, hidden, user_name.as_deref())?;
        transaction.commit()?;
        Ok(result)
    }

    /// The people confirmed to have been in one meeting.
    ///
    /// The artifact pass reads this to know whose relationship paragraph the
    /// meeting that just landed changed. Confirmed only: a suggested link is a
    /// guess, and writing a summary from one would put a guess under a name.
    pub(crate) fn person_ids_for_meeting(
        &self,
        meeting_id: MeetingSessionId,
    ) -> Result<Vec<PersonId>, StoreError> {
        let connection = self.connection()?;
        confirmed_person_ids_in(&connection, meeting_id)
    }
}

pub(in crate::meeting::store) fn confirmed_person_ids_in(
    connection: &Connection,
    meeting_id: MeetingSessionId,
) -> Result<Vec<PersonId>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT p.id
           FROM meeting_person_links l
           JOIN persons p ON p.id = l.person_id
          WHERE l.meeting_id = ?1 AND l.confidence = 'confirmed'
          ORDER BY p.display_name COLLATE NOCASE, p.id",
    )?;
    let ids = statement
        .query_map([meeting_id.uuid().to_string()], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    ids.into_iter()
        .map(|id| {
            Uuid::parse_str(&id)
                .map(PersonId)
                .map_err(|_| StoreError::Corrupt)
        })
        .collect()
}

/// `hidden` as the JSON array a query's `json_each` reads.
fn hidden_json(hidden: &HashSet<MeetingSessionId>) -> String {
    serde_json::Value::from(
        hidden
            .iter()
            .map(|session_id| session_id.uuid().to_string())
            .collect::<Vec<_>>(),
    )
    .to_string()
}

pub(super) fn people_list_in(
    connection: &Connection,
    hidden: &HashSet<MeetingSessionId>,
) -> Result<PeopleListResult, StoreError> {
    let revision = people_revision_in(connection)?;
    let mut statement = connection.prepare(&format!(
        "SELECT p.id, p.display_name, p.aliases_json, p.calendar_emails_json,
                p.organization, p.created_at_utc_ms, p.updated_at_utc_ms,
                p.summary, p.summary_generated_at_utc_ms, p.summary_model_id,
                p.role, p.notes,
                SUM(CASE WHEN l.confidence = 'confirmed' THEN 1 ELSE 0 END),
                m.at_utc_ms,
                SUM(CASE WHEN l.confidence = 'suggested' THEN 1 ELSE 0 END),
                COALESCE(GROUP_CONCAT(DISTINCT l.source), ''),
                m.id,
                m.title,
                ({READABLE_ARTIFACT_CONTENT})
           FROM persons p
           LEFT JOIN meeting_person_links l ON l.person_id = p.id
                AND l.meeting_id NOT IN (SELECT value FROM json_each(?1))
           LEFT JOIN (
                SELECT s.id, s.title,
                       COALESCE(s.started_at_utc_ms, s.created_at_utc_ms) AS at_utc_ms
                  FROM meeting_sessions s
           ) m ON m.id = (
                SELECT l2.meeting_id
                  FROM meeting_person_links l2
                  JOIN meeting_sessions m2 ON m2.id = l2.meeting_id
                 WHERE l2.person_id = p.id AND l2.confidence = 'confirmed'
                   AND l2.meeting_id NOT IN (SELECT value FROM json_each(?1))
                 ORDER BY COALESCE(m2.started_at_utc_ms, m2.created_at_utc_ms) DESC,
                          m2.id DESC
                 LIMIT 1
           )
          GROUP BY p.id
          ORDER BY p.display_name COLLATE NOCASE, p.id"
    ))?;
    let rows = statement
        .query_map([hidden_json(hidden)], |row| {
            Ok((
                person_from_row(row)?,
                row.get::<_, i64>(12)?,
                row.get::<_, Option<i64>>(13)?,
                row.get::<_, i64>(14)?,
                row.get::<_, String>(15)?,
                row.get::<_, Option<String>>(16)?,
                row.get::<_, Option<String>>(17)?,
                row.get::<_, Option<String>>(18)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    let entries = rows
        .into_iter()
        .map(
            |(
                person,
                confirmed_count,
                last_meeting_at_utc_ms,
                suggested_count,
                source_csv,
                meeting_id,
                meeting_title,
                content_json,
            )| {
                let confirmed_count =
                    u64::try_from(confirmed_count).map_err(|_| StoreError::Corrupt)?;
                let suggested_count =
                    u64::try_from(suggested_count).map_err(|_| StoreError::Corrupt)?;
                let evidence_sources = evidence_sources_from_csv(&source_csv)?;
                let last_meeting = match (meeting_id, meeting_title, last_meeting_at_utc_ms) {
                    (Some(meeting_id), Some(title), Some(at_ms)) => {
                        let session_id = Uuid::parse_str(&meeting_id)
                            .map(MeetingSessionId::from_uuid)
                            .map_err(|_| StoreError::Corrupt)?;
                        Some(PersonListLastMeeting {
                            session_id,
                            title,
                            at_ms,
                            headline: person_meeting_headline_from_json(content_json.as_deref())?,
                        })
                    }
                    (None, None, None) => None,
                    _ => return Err(StoreError::Corrupt),
                };
                Ok(PersonListEntry {
                    person,
                    meetings_count: confirmed_count,
                    last_meeting_at_utc_ms,
                    suggested_count,
                    evidence_sources,
                    confirmed_count,
                    last_meeting,
                })
            },
        )
        .collect::<Result<Vec<_>, StoreError>>()?;
    Ok(PeopleListResult {
        schema_version: SCHEMA_VERSION,
        revision,
        entries,
    })
}

fn person_detail_in(
    connection: &Connection,
    person_id: PersonId,
    hidden: &HashSet<MeetingSessionId>,
    user_name: Option<&str>,
) -> Result<PersonDetailResult, StoreError> {
    let revision = people_revision_in(connection)?;
    let person = person_by_id_in(connection, person_id)?;
    let mut facts = facts_for_person_in(connection, &person, user_name)?;
    gate_continuity_facts_in(connection, &mut facts)?;
    facts
        .open_loops
        .retain(|open| !hidden.contains(&open.meeting_id));
    facts
        .commitments
        .retain(|commitment| !hidden.contains(&commitment.meeting_id));
    let mut links = links_for_person_in(connection, person_id)?;
    links.retain(|link| !hidden.contains(&link.meeting.id));
    let documents = document_summaries_in(connection, person_id)?;
    let talk_share_avg_permille = talk_share_average_in(connection, &person, hidden)?;
    let (recorded_ms, ledger_outcomes) = confirmed_totals_in(connection, person_id, hidden)?;
    let contact = contact_card_in(connection, person_id)?;
    let plans_without_record = plans_without_record_in(connection, &person, hidden)?;
    Ok(PersonDetailResult {
        schema_version: SCHEMA_VERSION,
        revision,
        detail: PersonDetail {
            person,
            links,
            open_loops: facts.open_loops,
            commitments: facts.commitments,
            talk_share_avg_permille,
            recorded_ms,
            ledger_outcomes,
            documents,
            contact,
            plans_without_record,
        },
    })
}

/// How many meetings and how many open loops an organization page carries.
///
/// An organization is a handful of people, and its page answers "where does
/// this account stand" rather than "list everything". The number is the plane's
/// own page size, because these are the same rows out of the same corpus.
const ORGANIZATION_PAGE_ROWS: usize = 25;

fn organization_detail_in(
    connection: &Connection,
    slug: &str,
    hidden: &HashSet<MeetingSessionId>,
    user_name: Option<&str>,
) -> Result<OrganizationDetailResult, StoreError> {
    let slug = organization_slug(slug);
    let list = people_list_in(connection, hidden)?;
    let people = list
        .entries
        .into_iter()
        .filter(|entry| {
            entry
                .person
                .organization
                .as_deref()
                .is_some_and(|organization| organization_slug(organization) == slug)
        })
        .collect::<Vec<_>>();
    let name = people
        .first()
        .and_then(|entry| entry.person.organization.clone())
        .ok_or(StoreError::NotFound)?;

    let mut recent_meetings = Vec::new();
    let mut seen_meetings = HashSet::new();
    let mut open_loops = Vec::new();
    for entry in &people {
        let mut facts = facts_for_person_in(connection, &entry.person, user_name)?;
        gate_continuity_facts_in(connection, &mut facts)?;
        facts
            .meetings
            .retain(|meeting| !hidden.contains(&meeting.id));
        facts
            .open_loops
            .retain(|open| !hidden.contains(&open.meeting_id));
        for meeting in facts.meetings {
            // Two people from one organization in one meeting is the ordinary
            // case, and the meeting happened once.
            if seen_meetings.insert(meeting.id) {
                recent_meetings.push(meeting);
            }
        }
        // Already open-only: `facts_for_person_in` keeps a loop row on a
        // person's page only while it is open.
        open_loops.extend(facts.open_loops);
    }
    recent_meetings.sort_by(|left, right| {
        right
            .at_utc_ms
            .cmp(&left.at_utc_ms)
            .then_with(|| left.id.uuid().cmp(&right.id.uuid()))
    });
    recent_meetings.truncate(ORGANIZATION_PAGE_ROWS);
    open_loops.sort_by(|left, right| {
        right
            .at_utc_ms
            .cmp(&left.at_utc_ms)
            .then_with(|| left.loop_id.as_str().cmp(right.loop_id.as_str()))
    });
    open_loops.truncate(ORGANIZATION_PAGE_ROWS);

    Ok(OrganizationDetailResult {
        schema_version: SCHEMA_VERSION,
        revision: list.revision,
        detail: OrganizationDetail {
            name,
            people,
            recent_meetings,
            open_loops,
        },
    })
}

/// The companies list: every organization slug its people carry, each read
/// through the same gated facts `organization_detail_in` lists, with a
/// meeting or an open item that several people share counted once.
fn companies_list_in(
    connection: &Connection,
    hidden: &HashSet<MeetingSessionId>,
    user_name: Option<&str>,
) -> Result<CompaniesListResult, StoreError> {
    struct Tally {
        name: String,
        people: u64,
        meetings: HashSet<MeetingSessionId>,
        last: Option<i64>,
        loops: HashSet<String>,
    }
    let list = people_list_in(connection, hidden)?;
    let mut tallies: HashMap<String, Tally> = HashMap::new();
    for entry in &list.entries {
        let Some(name) = entry.person.organization.as_deref() else {
            continue;
        };
        let slug = organization_slug(name);
        if slug.is_empty() {
            continue;
        }
        let mut facts = facts_for_person_in(connection, &entry.person, user_name)?;
        gate_continuity_facts_in(connection, &mut facts)?;
        facts
            .meetings
            .retain(|meeting| !hidden.contains(&meeting.id));
        facts
            .open_loops
            .retain(|open| !hidden.contains(&open.meeting_id));
        let tally = tallies.entry(slug).or_insert_with(|| Tally {
            name: name.to_owned(),
            people: 0,
            meetings: HashSet::new(),
            last: None,
            loops: HashSet::new(),
        });
        tally.people += 1;
        for meeting in facts.meetings {
            tally.last = tally.last.max(Some(meeting.at_utc_ms));
            tally.meetings.insert(meeting.id);
        }
        tally.loops.extend(
            facts
                .open_loops
                .into_iter()
                .map(|open| open.loop_id.as_str().to_owned()),
        );
    }
    let mut companies = tallies
        .into_iter()
        .map(|(slug, tally)| CompanySummary {
            name: tally.name,
            slug,
            people_count: tally.people,
            meetings_count: u64::try_from(tally.meetings.len()).unwrap_or(u64::MAX),
            last_meeting_at_utc_ms: tally.last,
            open_loops_count: u64::try_from(tally.loops.len()).unwrap_or(u64::MAX),
        })
        .collect::<Vec<_>>();
    companies.sort_by(|left, right| {
        right
            .last_meeting_at_utc_ms
            .cmp(&left.last_meeting_at_utc_ms)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.slug.cmp(&right.slug))
    });
    Ok(CompaniesListResult {
        schema_version: SCHEMA_VERSION,
        revision: list.revision,
        companies,
    })
}

fn meeting_people_context_in(
    connection: &Connection,
    meeting_id: MeetingSessionId,
    hidden: &HashSet<MeetingSessionId>,
    user_name: Option<&str>,
) -> Result<MeetingPeopleContextResult, StoreError> {
    let revision = people_revision_in(connection)?;
    let mut statement = connection.prepare(
        "SELECT p.id, l.source
           FROM meeting_person_links l
           JOIN persons p ON p.id = l.person_id
          WHERE l.meeting_id = ?1 AND l.confidence = 'confirmed'
          ORDER BY p.display_name COLLATE NOCASE, p.id",
    )?;
    let linked = statement
        .query_map([meeting_id.uuid().to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);

    let mut rows = Vec::with_capacity(linked.len());
    for (person_id, evidence_source) in linked {
        let person_id = Uuid::parse_str(&person_id)
            .map(PersonId)
            .map_err(|_| StoreError::Corrupt)?;
        let person = person_by_id_in(connection, person_id)?;
        let mut facts = facts_for_person_in(connection, &person, user_name)?;
        gate_continuity_facts_in(connection, &mut facts)?;
        facts
            .meetings
            .retain(|meeting| !hidden.contains(&meeting.id));
        facts
            .open_loops
            .retain(|open| !hidden.contains(&open.meeting_id));
        // The facts list runs newest first with a fixed tie-break, so the
        // meetings before this one are the ones after it in that list. A
        // later meeting must not pass for an earlier one: the oldest of
        // three has nobody before it, whatever came after.
        let prior = facts
            .meetings
            .iter()
            .position(|meeting| meeting.id == meeting_id)
            .map_or(&[][..], |position| &facts.meetings[position + 1..]);
        let prior_meetings = u64::try_from(prior.len()).map_err(|_| StoreError::Corrupt)?;
        let last_prior_meeting = prior.first().map(|meeting| PersonBriefingLastMeeting {
            id: meeting.id,
            title: meeting.title.clone(),
            at_utc_ms: meeting.at_utc_ms,
            headline: meeting.headline.clone(),
        });
        let top_open_loop = facts
            .open_loops
            .iter()
            .find(|open_loop| {
                prior
                    .iter()
                    .any(|meeting| meeting.id == open_loop.meeting_id)
            })
            .cloned();
        rows.push(MeetingPersonContextRow {
            person_id,
            display_name: person.display_name,
            evidence_source: source_from_db(&evidence_source)?,
            prior_meetings,
            last_prior_meeting,
            top_open_loop,
        });
    }
    Ok(MeetingPeopleContextResult {
        schema_version: SCHEMA_VERSION,
        revision,
        rows,
    })
}

fn evidence_sources_from_csv(value: &str) -> Result<Vec<PersonLinkSource>, StoreError> {
    let mut sources = value
        .split(',')
        .filter(|source| !source.is_empty())
        .map(source_from_db)
        .collect::<Result<Vec<_>, _>>()?;
    sources.sort_by_key(|source| match source {
        PersonLinkSource::Calendar => 0,
        PersonLinkSource::Speaker => 1,
        PersonLinkSource::Title => 2,
        PersonLinkSource::Transcript => 3,
        PersonLinkSource::Manual => 4,
    });
    sources.dedup();
    Ok(sources)
}

pub(in crate::meeting::store) fn calendar_context_in(
    connection: &Connection,
    attendees: &[CalendarAttendee],
    user_name: Option<&str>,
) -> Result<PersonContextResult, StoreError> {
    let people = all_people_in(connection)?;
    let emails = attendees
        .iter()
        .filter(|attendee| !attendee.is_self)
        .filter_map(|attendee| attendee.email.as_deref())
        .map(normalized_email)
        .collect::<HashSet<_>>();
    let person_ids = people
        .into_iter()
        .filter(|person| {
            person
                .calendar_emails
                .iter()
                .map(|email| normalized_email(email))
                .any(|email| emails.contains(&email))
        })
        .map(|person| person.id)
        .collect::<Vec<_>>();
    context_for_ids_in(connection, &person_ids, user_name)
}

pub(in crate::meeting::store) fn continuity_summary_in(
    connection: &Connection,
    meeting_id: MeetingSessionId,
    user_name: Option<&str>,
) -> Result<(u64, usize), StoreError> {
    let mut statement = connection.prepare(
        "SELECT person_id FROM meeting_person_links
          WHERE meeting_id = ?1 AND confidence = 'confirmed'",
    )?;
    let ids = statement
        .query_map([meeting_id.uuid().to_string()], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut largest_series = 0;
    let mut carried = 0;
    for id in ids {
        let id = Uuid::parse_str(&id).map_err(|_| StoreError::Corrupt)?;
        let person = person_by_id_in(connection, PersonId(id))?;
        let facts = facts_for_person_in(connection, &person, user_name)?;
        largest_series = largest_series.max(
            facts
                .meetings
                .first()
                .map_or(0, |meeting| meeting.series_number),
        );
        carried += facts
            .open_loops
            .iter()
            .filter(|open_loop| {
                open_loop.meeting_id == meeting_id && open_loop.carried_since_at_utc_ms.is_some()
            })
            .count();
    }
    Ok((largest_series, carried))
}

fn context_for_ids_in(
    connection: &Connection,
    person_ids: &[PersonId],
    user_name: Option<&str>,
) -> Result<PersonContextResult, StoreError> {
    let revision = people_revision_in(connection)?;
    let mut rows = Vec::with_capacity(person_ids.len());
    for person_id in person_ids {
        let person = person_by_id_in(connection, *person_id)?;
        let mut facts = facts_for_person_in(connection, &person, user_name)?;
        gate_continuity_facts_in(connection, &mut facts)?;
        let last = facts
            .meetings
            .first()
            .map(|meeting| PersonBriefingLastMeeting {
                id: meeting.id,
                title: meeting.title.clone(),
                at_utc_ms: meeting.at_utc_ms,
                headline: meeting.headline.clone(),
            });
        let meetings_count =
            u64::try_from(facts.meetings.len()).map_err(|_| StoreError::Corrupt)?;
        let waiting_on_count = u64::try_from(
            facts
                .open_loops
                .iter()
                .filter(|open| open.direction == MeetingLoopDirection::WaitingOn)
                .count(),
        )
        .map_err(|_| StoreError::Corrupt)?;
        let open_loop_count =
            u64::try_from(facts.open_loops.len()).map_err(|_| StoreError::Corrupt)?;
        facts.open_loops.truncate(3);
        facts.commitments.truncate(3);
        rows.push(PersonBriefingRow {
            person_id: person.id,
            display_name: person.display_name,
            meetings_count,
            last,
            open_loops: facts.open_loops,
            waiting_on_count,
            open_loop_count,
            commitments: facts.commitments,
        });
    }
    Ok(PersonContextResult {
        schema_version: SCHEMA_VERSION,
        revision,
        rows,
    })
}

fn gate_continuity_facts_in(
    connection: &Connection,
    facts: &mut PersonFacts,
) -> Result<(), StoreError> {
    if facts.meetings.is_empty() && facts.open_loops.is_empty() {
        return Ok(());
    }
    let eligible = successful_workflow_sessions_in(connection, WorkflowId::Continuity)?;
    for meeting in &mut facts.meetings {
        if !eligible.contains(&meeting.id) {
            meeting.series_number = 1;
        }
    }
    for open_loop in &mut facts.open_loops {
        if !eligible.contains(&open_loop.meeting_id) {
            open_loop.carried_since_at_utc_ms = None;
            open_loop.raised_in_meetings = 1;
        }
    }
    Ok(())
}

/// What the user owes `person` out of the meetings they were both in: the
/// open loops and the open commitments on the user's side, newest first.
pub(in crate::meeting::store) fn owed_to_in(
    connection: &Connection,
    person: &Person,
    user_name: Option<&str>,
) -> Result<(Vec<PersonOpenLoop>, Vec<PersonCommitment>), StoreError> {
    let mut facts = facts_for_person_in(connection, person, user_name)?;
    gate_continuity_facts_in(connection, &mut facts)?;
    facts
        .open_loops
        .retain(|open| open.direction == MeetingLoopDirection::Mine);
    facts.commitments.retain(|commitment| {
        commitment.direction == MeetingLoopDirection::Mine && commitment.status.is_open()
    });
    Ok((facts.open_loops, facts.commitments))
}

fn links_for_person_in(
    connection: &Connection,
    person_id: PersonId,
) -> Result<Vec<PersonMeetingLink>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT meeting_id, source, confidence
           FROM meeting_person_links
          WHERE person_id = ?1
          ORDER BY created_at_utc_ms DESC, meeting_id DESC",
    )?;
    let rows = statement
        .query_map([person_id.uuid().to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let continuity_enabled =
        super::super::workflows::workflow_enabled_in(connection, WorkflowId::Continuity)?;
    let eligible = if continuity_enabled {
        successful_workflow_sessions_in(connection, WorkflowId::Continuity)?
    } else {
        Default::default()
    };
    rows.into_iter()
        .map(|(meeting_id, source, confidence)| {
            let meeting_id = Uuid::parse_str(&meeting_id).map_err(|_| StoreError::Corrupt)?;
            let meeting_id = MeetingSessionId::from_uuid(meeting_id);
            let mut meeting = meeting_summary_in(connection, meeting_id, person_id)?;
            if !eligible.contains(&meeting_id) {
                meeting.series_number = 1;
            }
            Ok(PersonMeetingLink {
                meeting,
                source: source_from_db(&source)?,
                confidence: confidence_from_db(&confidence)?,
            })
        })
        .collect()
}

fn source_from_db(value: &str) -> Result<PersonLinkSource, StoreError> {
    match value {
        "calendar" => Ok(PersonLinkSource::Calendar),
        "speaker" => Ok(PersonLinkSource::Speaker),
        "title" => Ok(PersonLinkSource::Title),
        "transcript" => Ok(PersonLinkSource::Transcript),
        "manual" => Ok(PersonLinkSource::Manual),
        _ => Err(StoreError::Corrupt),
    }
}

fn confidence_from_db(value: &str) -> Result<PersonLinkConfidence, StoreError> {
    match value {
        "confirmed" => Ok(PersonLinkConfidence::Confirmed),
        "suggested" => Ok(PersonLinkConfidence::Suggested),
        _ => Err(StoreError::Corrupt),
    }
}
