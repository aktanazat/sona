//! Headless CLI verbs for Sona's next-gen 100x workflows:
//! `agent-brief`, `reconcile`, `review`, `signals`, `theme`, `book-reflow`,
//! `automation-test`, `schemas`, `schema-records`.

use super::{Tracker, WorkAnswer};
use crate::planning::work::blocks::{self, WorkBlockReflowReport};
use crate::planning::work::brief_export::{self, AgentBrief};
use crate::planning::work::day_theme::{self, AutomationBacktestReport, DailyThemePlan};
use crate::planning::work::pr_review::{self, TaskDiffReview};
use crate::planning::work::reconcile::{self, ReconcileReport};
use crate::planning::work::signals::{self, ObjectRecord, ObjectType, SignalsReport};
use crate::query::external::ExternalError;
use crate::query::QUERY_SCHEMA_VERSION;
use clap::Args;
use serde::Serialize;
use std::fmt::Write as _;

#[derive(Args, Clone, Debug, Eq, PartialEq)]
pub struct AgentBriefArgs {
    /// Also write the Markdown snapshot to ~/.sona/agent-brief.md.
    #[arg(long)]
    pub write: bool,
    /// Add a persistent correction/directive remembered on every future brief refresh.
    #[arg(long, value_name = "TEXT")]
    pub correct: Option<String>,
    /// Note kind when passing --correct: correction, priority, or style.
    #[arg(long, default_value = "correction")]
    pub kind: String,
}

#[derive(Args, Clone, Debug, Eq, PartialEq)]
pub struct ReconcileArgs {
    /// Apply detected status transitions and loop-closure comments (default is dry run).
    #[arg(long)]
    pub apply: bool,
    /// Optional git repo path to scan in addition to project-bound repos.
    #[arg(long, value_name = "PATH")]
    pub repo: Option<String>,
    /// Comma-separated channels to scan: git, gmail, imessage.
    #[arg(long, value_delimiter = ',')]
    pub channels: Option<Vec<String>>,
}

#[derive(Args, Clone, Debug, Eq, PartialEq)]
pub struct ReviewArgs {
    /// Task handle (S-12) or UUID to verify against the diff.
    #[arg(value_name = "TASK")]
    pub task: String,
    /// Path to the git repository (optional if bound to the task's project).
    #[arg(long, value_name = "PATH")]
    pub repo: Option<String>,
    /// Base git ref (e.g. main) to diff against HEAD.
    #[arg(long, value_name = "REF")]
    pub base: Option<String>,
    /// GitHub PR number or URL to review via `gh pr diff`.
    #[arg(long, value_name = "PR")]
    pub pr: Option<String>,
    /// Post the structured review as a comment on the task.
    #[arg(long)]
    pub post_comment: bool,
}

#[derive(Args, Clone, Debug, Eq, PartialEq)]
pub struct SignalsArgs {
    /// Lookback window in days (1-365).
    #[arg(long, default_value_t = 30)]
    pub days: u32,
    /// Limit clustering to one meeting folder name or id.
    #[arg(long, value_name = "FOLDER")]
    pub folder: Option<String>,
}

#[derive(Args, Clone, Debug, Eq, PartialEq)]
pub struct ThemeArgs {
    /// Today's theme words; omit to read the current theme and its matched shortlist.
    #[arg(value_name = "THEME")]
    pub theme: Option<String>,
    /// Optional day (YYYY-MM-DD); defaults to today.
    #[arg(long, value_name = "DAY")]
    pub day: Option<String>,
}

#[derive(Args, Clone, Debug, Eq, PartialEq)]
pub struct BookReflowArgs {
    /// Preview conflicted work blocks without moving calendar events.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args, Clone, Debug, Eq, PartialEq)]
pub struct AutomationTestArgs {
    /// Automation name or id to backtest read-only.
    #[arg(value_name = "AUTOMATION")]
    pub automation: String,
    /// Number of recent meetings to evaluate against (1-20).
    #[arg(long, default_value_t = 5)]
    pub last: u32,
}

#[derive(Args, Clone, Debug, Eq, PartialEq)]
pub struct SchemaRecordsArgs {
    /// Object type id or exact name.
    #[arg(value_name = "TYPE")]
    pub object_type: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum NextgenAnswer {
    AgentBrief(ExternalAgentBrief),
    Reconcile(ExternalReconcile),
    Review(ExternalReview),
    Signals(ExternalSignals),
    Theme(ExternalTheme),
    BookReflow(ExternalBookReflow),
    AutomationTest(ExternalAutomationTest),
    Schemas(ExternalSchemas),
    SchemaRecords(ExternalSchemaRecords),
}

#[derive(Clone, Debug, Serialize)]
pub struct ExternalAgentBrief {
    pub schema_version: u32,
    pub brief: AgentBrief,
}

#[derive(Clone, Debug, Serialize)]
pub struct ExternalReconcile {
    pub schema_version: u32,
    pub report: ReconcileReport,
}

#[derive(Clone, Debug, Serialize)]
pub struct ExternalReview {
    pub schema_version: u32,
    pub review: TaskDiffReview,
}

#[derive(Clone, Debug, Serialize)]
pub struct ExternalSignals {
    pub schema_version: u32,
    pub signals: SignalsReport,
}

#[derive(Clone, Debug, Serialize)]
pub struct ExternalTheme {
    pub schema_version: u32,
    pub plan: DailyThemePlan,
}

#[derive(Clone, Debug, Serialize)]
pub struct ExternalBookReflow {
    pub schema_version: u32,
    pub reflow: WorkBlockReflowReport,
}

#[derive(Clone, Debug, Serialize)]
pub struct ExternalAutomationTest {
    pub schema_version: u32,
    pub backtest: AutomationBacktestReport,
}

#[derive(Clone, Debug, Serialize)]
pub struct ExternalSchemas {
    pub schema_version: u32,
    pub types: Vec<ObjectType>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ExternalSchemaRecords {
    pub schema_version: u32,
    pub type_id: String,
    pub records: Vec<ObjectRecord>,
}

impl Tracker<'_> {
    pub async fn agent_brief(&self, args: &AgentBriefArgs) -> Result<WorkAnswer, ExternalError> {
        if let Some(text) = args.correct.as_deref().filter(|s| !s.trim().is_empty()) {
            self.applies("saving a brief note")?;
            let _ = brief_export::work_agent_brief_note_save(
                self.app.clone(),
                None,
                args.kind.clone(),
                text.to_string(),
            )
            .await
            .map_err(ExternalError::invalid)?;
        }
        let brief = brief_export::work_agent_brief(self.app.clone(), Some(args.write))
            .await
            .map_err(ExternalError::invalid)?;
        Ok(WorkAnswer::Nextgen(Box::new(NextgenAnswer::AgentBrief(
            ExternalAgentBrief {
                schema_version: QUERY_SCHEMA_VERSION,
                brief,
            },
        ))))
    }

    pub async fn reconcile(&self, args: &ReconcileArgs) -> Result<WorkAnswer, ExternalError> {
        if args.apply {
            self.applies("applying loop closure")?;
        }
        let report = reconcile::work_reconcile(
            self.app.clone(),
            Some(args.apply),
            args.repo.clone(),
            args.channels.clone(),
        )
        .await
        .map_err(ExternalError::invalid)?;
        Ok(WorkAnswer::Nextgen(Box::new(NextgenAnswer::Reconcile(
            ExternalReconcile {
                schema_version: QUERY_SCHEMA_VERSION,
                report,
            },
        ))))
    }

    pub async fn review(&self, args: &ReviewArgs) -> Result<WorkAnswer, ExternalError> {
        let review = pr_review::work_task_review(
            self.app.clone(),
            args.task.clone(),
            args.repo.clone(),
            args.base.clone(),
            args.pr.clone(),
            Some(args.post_comment),
        )
        .await
        .map_err(ExternalError::invalid)?;
        Ok(WorkAnswer::Nextgen(Box::new(NextgenAnswer::Review(
            ExternalReview {
                schema_version: QUERY_SCHEMA_VERSION,
                review,
            },
        ))))
    }

    pub async fn signals(&self, args: &SignalsArgs) -> Result<WorkAnswer, ExternalError> {
        let report = signals::work_signals(self.app.clone(), Some(args.days), args.folder.clone())
            .await
            .map_err(ExternalError::invalid)?;
        Ok(WorkAnswer::Nextgen(Box::new(NextgenAnswer::Signals(
            ExternalSignals {
                schema_version: QUERY_SCHEMA_VERSION,
                signals: report,
            },
        ))))
    }

    pub async fn theme(&self, args: &ThemeArgs) -> Result<WorkAnswer, ExternalError> {
        if args.theme.is_some() {
            self.applies("setting today's theme")?;
        }
        let plan =
            day_theme::work_day_theme(self.app.clone(), args.theme.clone(), args.day.clone())
                .await
                .map_err(ExternalError::invalid)?;
        Ok(WorkAnswer::Nextgen(Box::new(NextgenAnswer::Theme(
            ExternalTheme {
                schema_version: QUERY_SCHEMA_VERSION,
                plan,
            },
        ))))
    }

    pub async fn book_reflow(&self, args: &BookReflowArgs) -> Result<WorkAnswer, ExternalError> {
        if !args.dry_run {
            self.applies("booking a time block")?;
        }
        let reflow = blocks::work_blocks_reflow(self.app.clone(), args.dry_run)
            .await
            .map_err(ExternalError::invalid)?;
        Ok(WorkAnswer::Nextgen(Box::new(NextgenAnswer::BookReflow(
            ExternalBookReflow {
                schema_version: QUERY_SCHEMA_VERSION,
                reflow,
            },
        ))))
    }

    pub async fn automation_test(
        &self,
        args: &AutomationTestArgs,
    ) -> Result<WorkAnswer, ExternalError> {
        let backtest = day_theme::work_automation_test(
            self.app.clone(),
            args.automation.clone(),
            Some(args.last),
        )
        .await
        .map_err(ExternalError::invalid)?;
        Ok(WorkAnswer::Nextgen(Box::new(
            NextgenAnswer::AutomationTest(ExternalAutomationTest {
                schema_version: QUERY_SCHEMA_VERSION,
                backtest,
            }),
        )))
    }

    pub async fn schemas(&self) -> Result<WorkAnswer, ExternalError> {
        let types = signals::work_schema_list(self.app.clone())
            .await
            .map_err(ExternalError::invalid)?;
        Ok(WorkAnswer::Nextgen(Box::new(NextgenAnswer::Schemas(
            ExternalSchemas {
                schema_version: QUERY_SCHEMA_VERSION,
                types,
            },
        ))))
    }

    pub async fn schema_records(
        &self,
        args: &SchemaRecordsArgs,
    ) -> Result<WorkAnswer, ExternalError> {
        let types = signals::work_schema_list(self.app.clone())
            .await
            .map_err(ExternalError::invalid)?;
        let type_id = types
            .iter()
            .find(|t| t.id == args.object_type || t.name.eq_ignore_ascii_case(&args.object_type))
            .map(|t| t.id.clone())
            .ok_or_else(|| {
                ExternalError::invalid(format!("No object type named {}.", args.object_type))
            })?;
        let records = signals::work_schema_records(self.app.clone(), type_id.clone())
            .await
            .map_err(ExternalError::invalid)?;
        Ok(WorkAnswer::Nextgen(Box::new(NextgenAnswer::SchemaRecords(
            ExternalSchemaRecords {
                schema_version: QUERY_SCHEMA_VERSION,
                type_id,
                records,
            },
        ))))
    }
}

pub(super) fn text(answer: &NextgenAnswer, out: &mut String) {
    match answer {
        NextgenAnswer::AgentBrief(b) => {
            out.push_str(&b.brief.markdown);
            if let Some(p) = &b.brief.file_path {
                let _ = writeln!(out, "\nSaved to {p}");
            }
        }
        NextgenAnswer::Reconcile(r) => {
            let _ = writeln!(
                out,
                "Examined {} open task(s): {} match(es) ({}).",
                r.report.examined_tasks,
                r.report.matches.len(),
                if r.report.applied_mode {
                    "applied"
                } else {
                    "dry run"
                }
            );
            for m in &r.report.matches {
                let _ = writeln!(
                    out,
                    "  [{}] S-{} -> {}: {} ({})",
                    m.channel, m.task_number, m.proposed_action, m.summary, m.evidence
                );
            }
            for ch in &r.report.channels {
                let _ = writeln!(out, "Channel {}: {} — {}", ch.channel, ch.status, ch.detail);
            }
        }
        NextgenAnswer::Review(r) => {
            let _ = writeln!(
                out,
                "Review S-{} {} ({} core, {} secondary files)",
                r.review.task_number,
                r.review.task_title,
                r.review.core_files.len(),
                r.review.secondary_files.len()
            );
            let _ = writeln!(out, "{}\n", r.review.summary);
            for c in &r.review.checks {
                let _ = writeln!(out, "  [{}] {} — {}", c.status, c.requirement, c.evidence);
            }
            for risk in &r.review.risks {
                let _ = writeln!(out, "  Risk: {risk}");
            }
        }
        NextgenAnswer::Signals(s) => {
            let _ = writeln!(
                out,
                "Signals over last {}d ({} meetings scanned): {} cluster(s).",
                s.signals.days,
                s.signals.meetings_scanned,
                s.signals.clusters.len()
            );
            for cl in &s.signals.clusters {
                let _ = writeln!(
                    out,
                    "  {} ({} mentions across {} meeting(s))",
                    cl.topic, cl.occurrences, cl.distinct_meetings
                );
                for q in cl.quotes.iter().take(2) {
                    let _ = writeln!(out, "    - [{}] {}", q.meeting_title, q.quote);
                }
            }
        }
        NextgenAnswer::Theme(t) => {
            let _ = writeln!(out, "Theme ({}): {}", t.plan.day, t.plan.theme);
            for m in &t.plan.matched_tasks {
                let _ = writeln!(
                    out,
                    "  S-{} [{}] {} (score {})",
                    m.number, m.status, m.title, m.score
                );
            }
        }
        NextgenAnswer::BookReflow(b) => {
            let _ = writeln!(
                out,
                "Checked {} block(s): {} conflicted, {} moved{}.",
                b.reflow.checked,
                b.reflow.conflicted,
                b.reflow.moved,
                if b.reflow.dry_run { " (dry run)" } else { "" }
            );
            for row in &b.reflow.rows {
                let _ = writeln!(out, "  S-{} {}: {}", row.task_number, row.title, row.reason);
            }
        }
        NextgenAnswer::AutomationTest(a) => {
            let _ = writeln!(
                out,
                "Backtest '{}' over {} meeting(s): {} matched.",
                a.backtest.automation_name, a.backtest.examined, a.backtest.matched
            );
            for row in &a.backtest.rows {
                let _ = writeln!(
                    out,
                    "  [{}] {}: {}",
                    if row.matched_trigger { "MATCH" } else { "skip" },
                    row.meeting_title,
                    row.preview
                );
            }
        }
        NextgenAnswer::Schemas(s) => {
            for ty in &s.types {
                let _ = writeln!(
                    out,
                    "{} ({} fields, {} records)  {}",
                    ty.name,
                    ty.fields.len(),
                    ty.record_count,
                    ty.id
                );
            }
        }
        NextgenAnswer::SchemaRecords(sr) => {
            for rec in &sr.records {
                let vals = rec
                    .values
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let _ = writeln!(out, "{} — {}", rec.title, vals);
            }
        }
    }
}
