use super::*;
use crate::planning::schema;
use crate::planning::work::batches;
use crate::planning::work::inbox;
use crate::planning::work::items::NewItem;

const NOW: i64 = 1_780_000_000_000;

fn open_db() -> Connection {
    let conn = Connection::open_in_memory().expect("memory db");
    schema::apply_all(&conn).expect("schema");
    conn
}

fn make_task(conn: &Connection, title: &str, owner: &WorkOwner, priority: u8) -> WorkItem {
    items::insert(
        conn,
        &NewItem {
            title,
            details: None,
            status: WorkStatus::NotStarted,
            priority,
            project_id: None,
            milestone_id: None,
            owner,
            due_at_ms: None,
            label_ids: &[],
            source_loop_id: None,
            recurrence: None,
        },
        WorkActor::Me,
        NOW - 86_400_000,
    )
    .expect("task")
}

fn verdict(task: &WorkItem, call: SortCall) -> SortVerdict {
    SortVerdict {
        task_id: task.id.clone(),
        call,
        held_up: false,
        person_id: None,
        duplicate_of: None,
        reason: "Because.".to_owned(),
        evidence: matches!(call, SortCall::Done | SortCall::Moot | SortCall::Duplicate)
            .then(|| "PR #1 merged 2026-11-30".to_owned()),
    }
}

fn answered(handle: &str, call: SortCall) -> Answered {
    Answered {
        handle: handle.to_owned(),
        verdict: call,
        now: None,
        person: None,
        duplicate_of: None,
        evidence: None,
        reason: Some("Because.".to_owned()),
    }
}

fn gathered_by_handle(gathered: &[Gathered]) -> HashMap<String, &Gathered> {
    gathered
        .iter()
        .map(|task| (task.basis.handle.clone(), task))
        .collect()
}

fn ruling(
    conn: &mut Connection,
    gathered: &[Gathered],
    planned: Vec<(SortVerdict, Vec<Move>)>,
) -> Ruling {
    Ruling {
        judged_on: gathered
            .iter()
            .map(|task| {
                (
                    task.item.id.clone(),
                    (task.hash.clone(), task.item.revision),
                )
            })
            .collect(),
        handles: gathered
            .iter()
            .map(|task| (task.item.id.clone(), task.basis.handle.clone()))
            .collect(),
        planned,
        unjudged: Vec::new(),
        run_id: claim(conn, NOW)
            .expect("claim")
            .expect("no run holds the lease"),
        error: None,
    }
}

fn planned_for(gathered: &[Gathered], verdicts: Vec<SortVerdict>) -> Vec<(SortVerdict, Vec<Move>)> {
    verdicts
        .into_iter()
        .map(|verdict| {
            let task = gathered
                .iter()
                .find(|task| task.item.id == verdict.task_id)
                .expect("judged task");
            let steps = moves(&verdict, &task.item, task.doer.as_deref(), &task.set_by_you);
            (verdict, steps)
        })
        .collect()
}

#[test]
fn a_close_without_evidence_and_a_wait_on_a_stranger_are_refused() {
    let conn = open_db();
    let first = make_task(&conn, "Ship the page", &WorkOwner::Myself, 0);
    let second = make_task(&conn, "Get the merge", &WorkOwner::Myself, 0);
    let third = make_task(&conn, "Ask for access", &WorkOwner::Myself, 0);
    let gathered = gather(&conn, &HashMap::new()).expect("gather");
    let open = gathered_by_handle(&gathered);
    let people = HashMap::from([("fenil".to_owned(), "person-1".to_owned())]);
    let mut waiting_known = answered(&format!("S-{}", third.number), SortCall::Waiting);
    waiting_known.person = Some("Fenil".to_owned());
    waiting_known.now = Some(true);
    let mut waiting_stranger = answered(&format!("S-{}", second.number), SortCall::Waiting);
    waiting_stranger.person = Some("Nobody Known".to_owned());

    let (verdicts, refused) = check(
        vec![
            answered(&format!("S-{}", first.number), SortCall::Done),
            waiting_stranger,
            waiting_known,
        ],
        &open,
        &open,
        &people,
    );

    assert_eq!(verdicts.len(), 1);
    let kept = &verdicts[&third.id];
    assert_eq!(kept.person_id.as_deref(), Some("person-1"));
    assert!(kept.held_up);
    assert!(refused
        .iter()
        .any(|line| line.contains("done without evidence")));
    assert!(refused.iter().any(|line| line.contains("does not know")));
}

#[test]
fn a_duplicate_must_point_at_another_open_task_that_is_not_itself_a_duplicate() {
    let conn = open_db();
    let a = make_task(&conn, "Write the brief", &WorkOwner::Myself, 0);
    let b = make_task(&conn, "Draft the brief", &WorkOwner::Myself, 0);
    let c = make_task(&conn, "Brief, again", &WorkOwner::Myself, 0);
    let gathered = gather(&conn, &HashMap::new()).expect("gather");
    let open = gathered_by_handle(&gathered);
    let dup = |task: &WorkItem, of: &WorkItem| {
        let mut answer = answered(&format!("S-{}", task.number), SortCall::Duplicate);
        answer.duplicate_of = Some(format!("S-{}", of.number));
        answer.evidence = Some("same words".to_owned());
        answer
    };
    let mut onto_itself = dup(&a, &a);
    onto_itself.handle = format!("S-{}", a.number);

    let (verdicts, refused) = check(
        vec![dup(&b, &c), dup(&c, &a), onto_itself],
        &open,
        &open,
        &HashMap::new(),
    );

    assert_eq!(
        verdicts.keys().cloned().collect::<Vec<_>>(),
        vec![c.id.clone()]
    );
    assert!(refused
        .iter()
        .any(|line| line.contains("itself marked a duplicate")));
    assert!(refused
        .iter()
        .any(|line| line.contains("not another open task")));
}

#[test]
fn fields_the_user_set_himself_are_left_alone() {
    let conn = open_db();
    let task = make_task(&conn, "Pick the runner", &WorkOwner::Nobody, 3);
    let set = HashSet::from([
        "owner".to_owned(),
        "priority".to_owned(),
        "status".to_owned(),
    ]);

    let mut needs_you = verdict(&task, SortCall::NeedsYou);
    needs_you.held_up = true;
    assert!(moves(&needs_you, &task, None, &set).is_empty());
    assert!(moves(&verdict(&task, SortCall::Done), &task, None, &set).is_empty());
    assert_eq!(
        moves(&verdict(&task, SortCall::Agent), &task, None, &set),
        vec![Move::Hand]
    );
}

#[test]
fn agent_work_leaves_the_user_s_list_and_is_handed_once() {
    let conn = open_db();
    let task = make_task(&conn, "Fix the export", &WorkOwner::Myself, 2);
    let none = HashSet::new();

    assert_eq!(
        moves(&verdict(&task, SortCall::Agent), &task, None, &none),
        vec![Move::Owner(WorkOwner::Nobody), Move::Hand]
    );
    assert_eq!(
        moves(
            &verdict(&task, SortCall::Agent),
            &task,
            Some("Codex"),
            &none
        ),
        vec![Move::Owner(WorkOwner::Nobody)]
    );
}

#[test]
fn held_up_work_is_raised_urgent_work_stays_and_the_rest_is_lowered() {
    let conn = open_db();
    let urgent = make_task(&conn, "Lock the card", &WorkOwner::Myself, 1);
    let medium = make_task(&conn, "Answer Swarnab", &WorkOwner::Myself, 3);
    let none = HashSet::new();
    let held = |task: &WorkItem| SortVerdict {
        held_up: true,
        ..verdict(task, SortCall::NeedsYou)
    };

    assert!(moves(&held(&urgent), &urgent, None, &none).is_empty());
    assert_eq!(
        moves(&held(&medium), &medium, None, &none),
        vec![Move::Priority(2)]
    );
    assert_eq!(
        moves(&verdict(&urgent, SortCall::NeedsYou), &urgent, None, &none),
        vec![Move::Priority(4)]
    );
}

#[test]
fn the_answer_is_read_from_inside_prose_or_a_code_fence() {
    let text = "Here you go:\n```json\n{\"tasks\":[{\"handle\":\"S-4\",\"verdict\":\"moot\",\"evidence\":\"cutoff 21 Nov passed\",\"reason\":\"The cutoff passed.\"}]}\n```\n";
    let answers = parse_answer(text).expect("parsed");
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].verdict, SortCall::Moot);
    assert!(parse_answer("no JSON here").is_err());
    assert!(parse_answer("{\"tasks\": [{\"handle\": \"S-1\", \"verdict\": \"maybe\"}]}").is_err());
}

#[test]
fn pull_request_links_are_found_once_each_and_nothing_else() {
    let text = "Merged in https://github.com/acme/site/pull/23. See (https://github.com/acme/site/pull/23) \
                and https://github.com/acme/site/issues/9, https://github.com/acme/api/pull/7/files";
    assert_eq!(
        pull_request_links(text),
        vec![
            "https://github.com/acme/site/pull/23".to_owned(),
            "https://github.com/acme/api/pull/7".to_owned()
        ]
    );
}

#[test]
fn the_facts_hash_ignores_what_the_sorter_itself_changes() {
    let mut conn = open_db();
    let task = make_task(&conn, "Fix the export", &WorkOwner::Myself, 3);
    let gathered = gather(&conn, &HashMap::new()).expect("gather");
    let before = gathered[0].hash.clone();
    let planned = planned_for(&gathered, vec![verdict(&task, SortCall::Agent)]);

    {
        let ruled = ruling(&mut conn, &gathered, planned);
        write_run(&mut conn, None, &ruled, NOW)
    }
    .expect("run");

    let after = gather(&conn, &HashMap::new()).expect("gather again");
    assert_eq!(after[0].owner, "nobody");
    assert_eq!(after[0].doer.as_deref(), Some(AGENT));
    assert_eq!(after[0].hash, before);
}

#[test]
fn a_task_changed_after_it_was_judged_is_left_for_the_next_run() {
    let mut conn = open_db();
    let task = make_task(&conn, "Send the notes", &WorkOwner::Myself, 0);
    let gathered = gather(&conn, &HashMap::new()).expect("gather");
    let planned = planned_for(&gathered, vec![verdict(&task, SortCall::Moot)]);
    items::apply(
        &conn,
        &task.id,
        &WorkPatch {
            title: Some("Send the notes today".to_owned()),
            ..WorkPatch::default()
        },
        crate::planning::work::types::WorkActivityKind::Status,
        WorkActor::Me,
        NOW - 1,
    )
    .expect("the user edits it mid-run");

    let done = {
        let ruled = ruling(&mut conn, &gathered, planned);
        write_run(&mut conn, None, &ruled, NOW)
    }
    .expect("run");

    assert_eq!(done.value, 0);
    assert_eq!(
        items::item(&conn, &task.id).expect("task").status,
        WorkStatus::NotStarted
    );
    assert!(stored(&conn).expect("verdicts").is_empty());
}

#[test]
fn one_run_is_one_notice_and_its_undo_puts_back_what_the_user_left_alone() {
    let mut conn = open_db();
    let decide = make_task(&conn, "Pick the runner", &WorkOwner::Nobody, 0);
    let build = make_task(&conn, "Fix the export", &WorkOwner::Myself, 3);
    let finished = make_task(&conn, "Merge the page", &WorkOwner::Myself, 3);
    let gathered = gather(&conn, &HashMap::new()).expect("gather");
    let held = SortVerdict {
        held_up: true,
        ..verdict(&decide, SortCall::NeedsYou)
    };
    let planned = planned_for(
        &gathered,
        vec![
            held,
            verdict(&build, SortCall::Agent),
            verdict(&finished, SortCall::Done),
        ],
    );

    let done = {
        let ruled = ruling(&mut conn, &gathered, planned);
        write_run(&mut conn, None, &ruled, NOW)
    }
    .expect("run");

    assert_eq!(done.value, 5);
    let decided = items::item(&conn, &decide.id).expect("decide");
    assert_eq!(decided.owner(), WorkOwner::Myself);
    assert_eq!(decided.priority, 2);
    assert_eq!(
        items::item(&conn, &build.id).expect("build").owner(),
        WorkOwner::Nobody
    );
    assert_eq!(
        agents::doer(&conn, &build.id)
            .expect("doer")
            .map(|doer| doer.agent)
            .as_deref(),
        Some(AGENT)
    );
    assert_eq!(
        items::item(&conn, &finished.id).expect("finished").status,
        WorkStatus::Done
    );
    let notices = inbox::notifications(&conn, inbox::Shown::default(), NOW).expect("inbox");
    assert_eq!(notices.len(), 1);
    let summary = notices[0].to.clone().unwrap_or_default();
    assert!(summary.contains("closed 1 task as done"), "{summary}");
    assert!(summary.contains("handed 1 task to an agent"), "{summary}");
    assert!(summary.contains("gave you 1 task"), "{summary}");

    items::apply(
        &conn,
        &decide.id,
        &WorkPatch {
            priority: Some(1),
            ..WorkPatch::default()
        },
        crate::planning::work::types::WorkActivityKind::Status,
        WorkActor::Me,
        NOW + 1,
    )
    .expect("the user makes it urgent");
    let change = Change {
        operation_id: "",
        actor: WorkActor::Me,
        at_ms: NOW + 2,
    };
    let undone =
        batches::undo(&conn, None, change, &notices[0].id, &mut Effects::default()).expect("undo");

    assert_eq!(undone.restored, 4);
    assert_eq!(undone.skipped, 1);
    let decided = items::item(&conn, &decide.id).expect("decide");
    assert_eq!(decided.owner(), WorkOwner::Nobody);
    assert_eq!(decided.priority, 1);
    assert_eq!(
        items::item(&conn, &build.id).expect("build").owner(),
        WorkOwner::Myself
    );
    assert!(agents::doer(&conn, &build.id).expect("doer").is_none());
    assert_eq!(
        items::item(&conn, &finished.id).expect("finished").status,
        WorkStatus::NotStarted
    );
}

#[test]
fn a_comment_after_judging_leaves_the_task_for_the_next_run() {
    let mut conn = open_db();
    let task = make_task(&conn, "Merge PR 9", &WorkOwner::Myself, 0);
    let gathered = gather(&conn, &HashMap::new()).expect("gather");
    let planned = planned_for(&gathered, vec![verdict(&task, SortCall::Done)]);
    comments::add(
        &conn,
        WorkCommentSubject::Task,
        &task.id,
        None,
        Author {
            actor: WorkActor::Agent,
            agent: Some("OMP"),
        },
        "PR 9 was reverted; still open.",
        NOW - 1,
    )
    .expect("a comment lands while the judge thinks");

    let done = {
        let ruled = ruling(&mut conn, &gathered, planned);
        write_run(&mut conn, None, &ruled, NOW)
    }
    .expect("run");

    assert_eq!(done.value, 0);
    assert_eq!(
        items::item(&conn, &task.id).expect("task").status,
        WorkStatus::NotStarted
    );
}

#[test]
fn an_agent_the_user_took_off_is_not_put_back() {
    let mut conn = open_db();
    let task = make_task(&conn, "Fix the export", &WorkOwner::Myself, 0);
    let gathered = gather(&conn, &HashMap::new()).expect("gather");
    let planned = planned_for(&gathered, vec![verdict(&task, SortCall::Agent)]);
    {
        let ruled = ruling(&mut conn, &gathered, planned);
        write_run(&mut conn, None, &ruled, NOW)
    }
    .expect("run");
    agents::set_doer(&conn, &task.id, None, NOW + 1).expect("the user takes the agent off");

    let again = gather(&conn, &HashMap::new()).expect("gather again");
    let planned = planned_for(&again, vec![verdict(&task, SortCall::Agent)]);

    assert!(planned[0].1.iter().all(|step| *step != Move::Hand));
}

#[test]
fn an_owner_and_priority_he_picked_when_creating_stay() {
    let conn = open_db();
    let fenil = WorkOwner::Person {
        person_id: "person-1".to_owned(),
    };
    let task = make_task(&conn, "Fenil approves the budget", &fenil, 1);
    let gathered = gather(&conn, &HashMap::new()).expect("gather");

    let planned = planned_for(&gathered, vec![verdict(&task, SortCall::NeedsYou)]);

    assert!(planned[0].1.is_empty(), "{:?}", planned[0].1);
}

#[test]
fn a_closed_task_shows_no_verdict() {
    let mut conn = open_db();
    let task = make_task(&conn, "Pick the runner", &WorkOwner::Myself, 0);
    let gathered = gather(&conn, &HashMap::new()).expect("gather");
    let planned = planned_for(&gathered, vec![verdict(&task, SortCall::NeedsYou)]);
    {
        let ruled = ruling(&mut conn, &gathered, planned);
        write_run(&mut conn, None, &ruled, NOW)
    }
    .expect("run");
    assert!(verdict_of(&conn, &task.id).expect("verdict").is_some());

    items::apply(
        &conn,
        &task.id,
        &WorkPatch {
            status: Some(WorkStatus::Done),
            ..WorkPatch::default()
        },
        crate::planning::work::types::WorkActivityKind::Status,
        WorkActor::Me,
        NOW + 1,
    )
    .expect("the user finishes it");

    assert!(verdict_of(&conn, &task.id).expect("verdict").is_none());
}

#[test]
fn the_sorter_s_own_moves_do_not_start_another_run_but_his_edits_do() {
    let mut conn = open_db();
    let task = make_task(&conn, "Fix the export", &WorkOwner::Myself, 3);
    let gathered = gather(&conn, &HashMap::new()).expect("gather");
    let planned = planned_for(&gathered, vec![verdict(&task, SortCall::Agent)]);
    let done = {
        let ruled = ruling(&mut conn, &gathered, planned);
        write_run(&mut conn, None, &ruled, NOW)
    }
    .expect("run");
    assert!(done.value > 0);

    assert!(!due_now(&conn, NOW + 1).expect("due"));

    items::apply(
        &conn,
        &task.id,
        &WorkPatch {
            title: Some("Fix the CSV export".to_owned()),
            ..WorkPatch::default()
        },
        crate::planning::work::types::WorkActivityKind::Status,
        WorkActor::Me,
        NOW + 2,
    )
    .expect("the user edits it");
    assert!(due_now(&conn, NOW + 3).expect("due"));
}

#[test]
fn a_running_sort_holds_the_lease_until_it_finishes_or_expires() {
    let mut conn = open_db();
    let first = claim(&mut conn, NOW).expect("claim").expect("free");

    assert!(claim(&mut conn, NOW + 1).expect("claim").is_none());
    assert!(!due_now(&conn, NOW + 1).expect("due"));
    assert!(claim(&mut conn, NOW + deadline_ms(1) + 1)
        .expect("claim")
        .is_some());

    finish(&conn, first, NOW + 2, 0, 0, None).expect("finish");
}
