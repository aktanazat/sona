/* Tool schemas map directly to Sona's CLI flags and `sona work` verbs.
 * Sona owns validation, corpus reads, tracker writes and consent. This server
 * holds no corpus state and provides no alternate write path. */

import { z } from "zod";

/** Which nouns `sona_search` will look through. */
export const SCOPES = [
  "all",
  "meetings",
  "dictations",
  "people",
  "loops",
  "notes",
  "tasks",
] as const;

/** Which loop rows `sona_action_items` keeps. */
export const STATUSES = ["open", "done"] as const;

/** Whose side of a loop `sona_action_items` keeps. */
export const SIDES = ["mine", "waiting"] as const;

/* A task filter condition, as `sona work list --filter` reads it. Sona owns
 * which fields, operators and values exist; this only keeps the shape. */
const CONDITION = z
  .object({
    field: z.string(),
    op: z.string(),
    values: z.array(z.union([z.string(), z.number()])),
  })
  .strict();

/* A condition, or a group of them of which any or all must hold, nested to
 * any depth. */
type FilterNode =
  | z.infer<typeof CONDITION>
  | { readonly any: readonly FilterNode[] }
  | { readonly all: readonly FilterNode[] };

const FILTER_NODE: z.ZodType<FilterNode> = z.lazy(() =>
  z.union([
    CONDITION,
    z.object({ any: z.array(FILTER_NODE).min(1) }).strict(),
    z.object({ all: z.array(FILTER_NODE).min(1) }).strict(),
  ]),
);

/* The one shape an argv can be built out of: a flat object of JSON scalars
 * and lists of strings, keyed by field name, plus lists of filter conditions.
 * Nothing here re-checks a value it can turn into an argument — Sona owns
 * what a scope is and what a limit may be — so the schema stops at "flat",
 * which is the only property this file actually relies on. A list of strings
 * is flat too: each entry becomes one argument. A list of conditions becomes
 * one JSON argument. */
export const TOOL_INPUT = z.record(
  z.string(),
  z.union([
    z.string(),
    z.number(),
    z.boolean(),
    z.null(),
    z.array(z.string()),
    z.array(FILTER_NODE),
    z.array(
      z.record(
        z.string(),
        z.union([z.string(), z.number(), z.boolean(), z.null(), z.array(z.string())]),
      ),
    ),
  ]),
);

export type ToolInput = z.infer<typeof TOOL_INPUT>;

/** The JSON schema of one filter condition, as published. */
const CONDITION_SCHEMA = {
  type: "object",
  properties: {
    field: {
      type: "string",
      enum: [
        "status",
        "priority",
        "owner",
        "delegate",
        "project",
        "milestone",
        "label",
        "parent",
        "cycle",
        "cycle_scope",
        "due",
        "created",
        "updated",
        "estimate",
        "for",
        "completed",
        "repeat",
      ],
      description: "The task field the condition reads.",
    },
    op: {
      type: "string",
      enum: [
        "is",
        "is_not",
        "any_of",
        "none_of",
        "includes_all",
        "includes_any",
        "before",
        "after",
      ],
      description:
        "How it compares. before and after take only due, created, updated and completed. For labels, is and includes_all need every value, any_of and includes_any any, is_not and none_of none.",
    },
    values: {
      type: "array",
      items: { type: ["string", "integer"] },
      description:
        "Ids or names; stored statuses (todo, in_progress, ...); priorities 0-4 or urgent, high, medium, low, none; me for the user; agent names (claude, codex, ...) for delegate; a task id or S-12 for parent; planned or added (joined its cycle after it began) for cycle_scope; points 0-64 for estimate; a person's id for for, the person the work is owed to; none for an empty field; cycle numbers, current or next; days as YYYY-MM-DD, today, tomorrow, yesterday, this_week, last_week, this_month, last_month or epoch ms (completed is the day it was marked done). For repeat, use set, none or the exact stored rule (for example, every monday).",
    },
  },
  required: ["field", "op", "values"],
  additionalProperties: false,
} as const;

/** The JSON schema of a filter group: conditions or further groups, any or
 * all of which must hold. */
const GROUP_SCHEMA = {
  type: "object",
  properties: {
    any: {
      type: "array",
      items: { type: "object" },
      description: "Conditions or groups, any one of which must hold.",
    },
    all: {
      type: "array",
      items: { type: "object" },
      description: "Conditions or groups, every one of which must hold.",
    },
  },
  additionalProperties: false,
} as const;

/** One entry of a filter list: a condition or a group. */
const FILTER_ITEM = { type: "object", anyOf: [CONDITION_SCHEMA, GROUP_SCHEMA] } as const;

/** One JSON-schema property as this server publishes it: a flat string,
 * number, integer or boolean field, optionally enumerated and bounded, a
 * list of strings, or a list of filter conditions. Typed so readers get the
 * enum without re-parsing the schema. */
export interface ToolProperty {
  readonly type: "string" | "number" | "integer" | "boolean" | "array" | readonly ["string" | "integer", "null"];
  readonly description: string;
  readonly enum?: readonly string[];
  readonly minimum?: number;
  readonly maximum?: number;
  readonly items?: { readonly type: "string" } | typeof FILTER_ITEM | ObjectSchema;
  readonly minItems?: number;
}

/** One list entry Sona reads whole as JSON: a patch step, a plan step, a choice. */
export interface ObjectSchema {
  readonly type: "object";
  readonly properties: Record<
    string,
    { readonly type: string | readonly string[]; readonly description: string; readonly enum?: readonly string[]; readonly items?: { readonly type: "string" } }
  >;
  readonly required: readonly string[];
  readonly additionalProperties: false;
}

export interface ToolDefinition {
  readonly name: string;
  readonly title: string;
  readonly description: string;
  /** Whether a call changes the user's data, and whether that change takes
   * something away the same tool cannot give back. Absent: read-only. */
  readonly mutates?: "changes" | "destroys";
  /** Published only when `SONA_MCP_TOOLS` asks for it. */
  readonly optIn?: true;
  /** A write that, called again with the same arguments, answers the first
   * result instead of changing anything more. */
  readonly idempotent?: true;
  readonly inputSchema: {
    readonly type: "object";
    readonly properties: Record<string, ToolProperty>;
    readonly required?: readonly string[];
    readonly additionalProperties: false;
  };
  /** The `sona` command line this call becomes. `agent` is the client's
   * name, which every task write passes on so Sona can say who changed it. */
  argv(input: ToolInput, agent?: string): string[];
}

/** An argument this server could not turn into a command line. */
export class SonaInputError extends Error {}

function text(input: ToolInput, key: string, required: true): string;
function text(input: ToolInput, key: string, required?: false): string | null;
function text(input: ToolInput, key: string, required = false): string | null {
  const value = input[key];
  if (value === undefined || value === null || value === "") {
    if (required) throw new SonaInputError(`${key} is required.`);
    return null;
  }
  const parsed = z.string().safeParse(value);
  if (!parsed.success) {
    throw new SonaInputError(`${key} must be a string.`);
  }
  return parsed.data;
}

/** A count, as the flag spells it. Sona bounds it; this only stringifies. */
function count(input: ToolInput, key: string): string | null {
  const value = input[key];
  if (value === undefined || value === null) return null;
  const parsed = z.number().int().safeParse(value);
  if (!parsed.success) {
    throw new SonaInputError(`${key} must be a whole number.`);
  }
  return String(parsed.data);
}

function requiredCount(input: ToolInput, key: string): string {
  const value = count(input, key);
  if (value === null) throw new SonaInputError(`${key} is required.`);
  return value;
}

function optional(flag: string, value: string | null): string[] {
  return value === null ? [] : [flag, value];
}

/* `sona work` flags are passed as `--flag=value`, so a title, name or search
 * that starts with a dash stays a value instead of becoming a flag. */
function assigned(flag: string, value: string | null): string[] {
  return value === null ? [] : [`${flag}=${value}`];
}

/** A string where empty is an answer: it clears the field. */
function cleared(flag: string, input: ToolInput, key: string): string[] {
  const value = input[key];
  if (value === undefined || value === null) return [];
  const parsed = z.string().safeParse(value);
  if (!parsed.success) {
    throw new SonaInputError(`${key} must be a string.`);
  }
  return [`${flag}=${parsed.data}`];
}

/** A field where JSON null clears it, spelled the way Sona clears it. */
function nullable(flag: string, input: ToolInput, key: string, clear: string): string[] {
  return input[key] === null ? [`${flag}=${clear}`] : cleared(flag, input, key);
}

/** What every `sona work` write takes: the operation, and who makes it. */
function writing(input: ToolInput, agent: string | undefined): string[] {
  return [
    ...assigned("--operation-id", text(input, "operation_id")),
    ...assigned("--agent", agent ?? null),
  ];
}

function flag(input: ToolInput, key: string): boolean {
  const value = input[key];
  if (value === undefined || value === null) return false;
  const parsed = z.boolean().safeParse(value);
  if (!parsed.success) {
    throw new SonaInputError(`${key} must be true or false.`);
  }
  return parsed.data;
}

/** Task handles or ids, comma- or space-separated, one argument each. */
function tasks(input: ToolInput, key: string): string[] {
  const found = text(input, key, true)
    .split(/[\s,]+/)
    .filter((task) => task !== "");
  if (found.length === 0) throw new SonaInputError(`${key} is required.`);
  return found;
}

/** A list of strings, one argument each, none of them empty. */
function strings(input: ToolInput, key: string): string[] {
  const parsed = z.array(z.string()).safeParse(input[key]);
  if (!parsed.success) {
    throw new SonaInputError(`${key} must be a list of strings.`);
  }
  const found = parsed.data.filter((value) => value.trim() !== "");
  if (found.length === 0) throw new SonaInputError(`${key} is required.`);
  return found;
}

/** Filter conditions, as the one JSON argument `--filter` reads. */
function conditions(input: ToolInput): string[] {
  const value = input.filter;
  if (value === undefined || value === null) return [];
  const parsed = z.array(FILTER_NODE).safeParse(value);
  if (!parsed.success) {
    throw new SonaInputError(
      "filter must be a list of {field, op, values} conditions and {any: [...]} or {all: [...]} groups.",
    );
  }
  return [`--filter=${JSON.stringify(parsed.data)}`];
}

/** Where an export goes: a Markdown folder or a CSV file, exactly one. */
function exportTarget(input: ToolInput): string[] {
  const directory = text(input, "directory");
  const path = text(input, "path");
  if ((directory === null) === (path === null)) {
    throw new SonaInputError("Name exactly one of directory (Markdown) or path (CSV).");
  }
  return directory === null ? [`--csv=${path}`] : [`--md=${directory}`];
}

/** A list of objects as the one JSON argument `flag` reads; Sona checks
 * each entry's fields. */
function objects(flagName: string, input: ToolInput, key: string, required: boolean): string[] {
  const value = input[key];
  if (value === undefined || value === null) {
    if (required) throw new SonaInputError(`${key} is required.`);
    return [];
  }
  const parsed = z.array(z.record(z.string(), z.unknown())).safeParse(value);
  if (!parsed.success) {
    throw new SonaInputError(`${key} must be a list of objects.`);
  }
  return [`${flagName}=${JSON.stringify(parsed.data)}`];
}

/** A project's links, one `--link` each; null or an empty list clears them. */
function links(input: ToolInput): string[] {
  const value = input.links;
  if (value === undefined) return [];
  const parsed = z.array(z.string()).nullable().safeParse(value);
  if (!parsed.success) {
    throw new SonaInputError("links must be a list of strings.");
  }
  const found = (parsed.data ?? []).filter((link) => link.trim() !== "");
  return found.length === 0 ? ["--link=none"] : found.map((link) => `--link=${link}`);
}

/** An attachment's metadata, one `--meta KEY=VALUE` each. */
function metadata(input: ToolInput): string[] {
  const value = input.metadata;
  if (value === undefined || value === null) return [];
  const parsed = z.array(z.string()).safeParse(value);
  if (!parsed.success) {
    throw new SonaInputError("metadata must be a list of KEY=VALUE strings.");
  }
  return parsed.data.map((pair) => `--meta=${pair}`);
}

function joined(flagName: string, input: ToolInput, key: string): string[] {
  const value = input[key];
  if (value === undefined || value === null) return [];
  const parsed = z.array(z.string()).safeParse(value);
  if (!parsed.success) {
    throw new SonaInputError(`${key} must be a list of strings.`);
  }
  return [`${flagName}=${parsed.data.map((entry) => entry.trim()).filter((entry) => entry !== "").join(",")}`];
}

const LIMIT = {
  type: "integer",
  minimum: 1,
  maximum: 100,
  description: "How many rows to return. Sona defaults to 25 and caps at 100.",
} as const;

const MEETING_ID = {
  type: "string",
  description:
    "The meeting's uuid, as it appears in a sona://meeting/<id> link or in the id field of a sona_search, sona_meetings or sona_meeting_list row.",
} as const;

const PROJECT_ID = {
  type: "string",
  description:
    "The exact saved project uuid returned by sona_project_list or sona_projects. Project titles are not ids.",
} as const;


const PERSON_ID = {
  type: "string",
  description:
    "The exact person uuid returned by sona_people. Do not guess identity from a name or calendar address.",
} as const;

const SINCE_UTC_MS = {
  type: "integer",
  description:
    "Comparison boundary in UTC milliseconds since the Unix epoch. Changes require retained evidence on both sides; missing earlier evidence is not proof nothing changed.",
} as const;

const WRITES =
  "This changes the user's Sona tasks. It needs Settings > Agents > External access and External mutations; with either off Sona refuses with consent_required and names the setting. Unless the user lets agents' changes apply in Settings > Agents, changes to a task's fields come back under proposed and wait for the user to accept them in Sona, a new task lands in Triage, and triage, duplicates, archiving and label changes are refused.";

const COMMENT_WRITES =
  "This changes the user's Sona tasks. It needs Settings > Agents > External access and External mutations; with either off Sona refuses with consent_required and names the setting.";

const COMMENT = {
  type: "string",
  description:
    "A comment's id, from sona_comment_list or the comments in sona_work_get.",
} as const;

const ATTACHMENT = {
  type: "string",
  description: "An attachment's id, from sona_task_attachments or the attachments in sona_work_get.",
} as const;

const CATALOG_WRITES =
  "This changes the user's Sona projects and people. It needs Settings > Agents > External access and External mutations, and Agents' changes set to Apply: with access or mutations off Sona refuses with consent_required, and while agents' changes wait for the user it refuses with invalid_request naming the setting. Nothing is proposed for later. dry_run:true shows the result without writing. A call that changes nothing answers with operation_id null.";

const PLANNING_WRITES =
  "This changes the user's Sona projects and cycles. It needs Settings > Agents > External access and External mutations, and Agents' changes set to Apply: with access or mutations off Sona refuses with consent_required, and while agents' changes wait for the user it refuses with invalid_request naming the setting. Nothing is proposed for later. dry_run:true shows the result without writing. Repeating an operation_id answers the first result again.";

const FILTER = {
  type: "array",
  items: FILTER_ITEM,
  description:
    'Conditions that must all hold, on top of the other filters: [{"field":"label","op":"includes_all","values":["bug","ui"]}, {"field":"due","op":"before","values":["today"]}]. A group {"any":[...]} holds when any of its conditions or groups does, {"all":[...]} when every one does, nested as deep as needed: [{"any":[{"field":"owner","op":"is","values":["me"]},{"field":"due","op":"is","values":["this_week"]}]}] is work that is mine or due this week.',
} as const;

const HEALTH = {
  type: "string",
  enum: ["on-track", "at-risk", "off-track"],
  description: "How the project is going.",
} as const;

const RESOLUTION = {
  type: "string",
  enum: ["day", "month", "quarter", "half-year", "year"],
  description: "How exactly the day is meant: a quarter shows as Q3. Sona reads day unless told. null clears it.",
} as const;

const PROJECT = {
  type: "string",
  description: "A project's name or id from sona_project_list.",
} as const;

const INITIATIVE = {
  type: "string",
  description: "An initiative's name or id from sona_initiative_list.",
} as const;

const PERSON = {
  type: "string",
  description:
    "A person's name, any name they go by, or their id from sona_person_list. Sona refuses a name that matches several.",
} as const;

const TASK = {
  type: "string",
  description: "A task: its handle (S-12), its number, or its id.",
} as const;

const COMMENT_ON = {
  project: {
    ...PROJECT,
    description: `The project the threads are on, instead of a task. ${PROJECT.description}`,
  },
  milestone: {
    type: "string",
    description: "With project, one of its milestones by name or id: the threads are on it.",
  },
  meeting: {
    type: "string",
    description:
      "A meeting's id from sona_meetings: the threads are on it, instead of a task. A meeting the user keeps on this Mac answers not_found.",
  },
  note: {
    type: "string",
    description: "A note's id from sona_notes: the threads are on it, instead of a task.",
  },
  initiative: {
    type: "string",
    description:
      "An initiative's name or id from sona_initiative_list: the threads are on it, instead of a task.",
  },
  update: {
    type: "string",
    description:
      "A project update's id from sona_project_update_list, or an initiative update's from sona_initiative_update_list: the threads are on it, instead of a task.",
  },
} as const;

/** What the comments are on: the flags naming a project, a milestone, a
 * meeting, a note, an initiative or an update, or the task as the trailing
 * argument. Exactly one. */
function commentOn(input: ToolInput) {
  const task = text(input, "task");
  const project = text(input, "project");
  const milestone = text(input, "milestone");
  const meeting = text(input, "meeting");
  const note = text(input, "note");
  const initiative = text(input, "initiative");
  const update = text(input, "update");
  const named = [task, project, meeting, note, initiative, update].filter(
    (value) => value !== null,
  ).length;
  if (named !== 1) {
    throw new SonaInputError(
      "Name exactly one of task, project, meeting, note, initiative or update.",
    );
  }
  if (milestone !== null && project === null) {
    throw new SonaInputError("milestone needs its project.");
  }
  return {
    flags: [
      ...assigned("--project", project),
      ...assigned("--milestone", milestone),
      ...assigned("--meeting", meeting),
      ...assigned("--note", note),
      ...assigned("--initiative", initiative),
      ...assigned("--update", update),
    ],
    task: task === null ? [] : [task],
  };
}

const TASKS = {
  type: "string",
  description: "Tasks, comma-separated: handles (S-12), numbers or ids.",
} as const;

const OPERATION_ID = {
  type: "string",
  description:
    "A UUID naming this change so a retry cannot apply it twice. Left out, Sona derives one from the request and the revisions it read, so repeating the same call is already safe.",
} as const;

const DRY_RUN = {
  type: "boolean",
  description: "Return what would change, field by field, and write nothing.",
} as const;

/** The fields `initiative-new` and `initiative-update` share. */
const INITIATIVE_FIELDS = {
  details: {
    type: "string",
    description: "Plain-text details. An empty string or null clears them.",
  },
  owner: {
    ...PERSON,
    description: `Who owns it: me (the user), or a person. ${PERSON.description} nobody, none or null clears it.`,
  },
  target: {
    type: "string",
    description: "The local target day: YYYY-MM-DD, today, tomorrow, or none or null to clear it.",
  },
  status: {
    type: "string",
    enum: ["backlog", "planned", "active", "paused", "completed", "canceled"],
    description: "Where the initiative stands. New ones start planned.",
  },
  parent: {
    ...INITIATIVE,
    description: `The initiative it sits under. ${INITIATIVE.description} none or null takes it to the top. An initiative cannot sit under itself or one of its own.`,
  },
  priority: {
    type: "string",
    enum: ["none", "urgent", "high", "medium", "low"],
    description: "How urgent it is. null clears it.",
  },
  labels: {
    type: "string",
    description:
      "Every label, by name or id from sona_work_labels, comma-separated; labels kept for tasks only are refused. Replaces the list; an empty string or null clears it.",
  },
  dry_run: DRY_RUN,
  operation_id: OPERATION_ID,
} as const;

function initiativeFlags(input: ToolInput, agent: string | undefined): string[] {
  return [
    ...nullable("--details", input, "details", ""),
    ...nullable("--owner", input, "owner", "none"),
    ...nullable("--target", input, "target", "none"),
    ...assigned("--status", text(input, "status")),
    ...nullable("--parent", input, "parent", "none"),
    ...nullable("--priority", input, "priority", "none"),
    ...nullable("--labels", input, "labels", ""),
    ...(flag(input, "dry_run") ? ["--dry-run"] : []),
    ...writing(input, agent),
    "--json",
  ];
}

const SESSION = {
  type: "string",
  description: "An agent session's id, from sona_session_start or sona_session_list.",
} as const;

const PATCH_STEP: ObjectSchema = {
  type: "object",
  properties: {
    field: {
      type: "string",
      enum: ["title", "description", "status", "priority", "owner", "due", "project", "milestone", "labels", "parent", "cycle", "repeat", "snooze", "estimate", "for", "delegate", "blocks", "blocked_by", "related", "duplicate_of", "links", "source"],
      description: "The field this step changes.",
    },
    op: {
      type: "string",
      enum: ["set", "add", "remove", "replace", "append", "prepend", "insert_before", "insert_after", "replace_text"],
      description: "labels: set, add or remove. description: replace, append, prepend, insert_before, insert_after or replace_text. blocks, blocked_by and related: add (default) or remove. links: add. Others take none.",
    },
    value: {
      type: ["string", "integer", "array", "null"],
      items: { type: "string" },
      description: "The new value: text, a name or id, a day (YYYY-MM-DD, today, tomorrow), a status (todo, in_progress, done), a priority; a list for labels; null clears. estimate: points, 0 to 64. for: the person the work is owed to, by name or id. delegate: an agent's name, null takes the task back. blocks, blocked_by, related: a task (S-12) or a list. duplicate_of: the task it repeats. links: a url or a list. source: a meeting's id.",
    },
    anchor: { type: "string", description: "For insert_before, insert_after and replace_text: text already in the description." },
  },
  required: ["field"],
  additionalProperties: false,
};

const PROJECT_PATCH_STEP: ObjectSchema = {
  type: "object",
  properties: {
    field: {
      type: "string",
      enum: ["description", "summary"],
      description: "The text this step edits: description (the details) or summary.",
    },
    op: {
      type: "string",
      enum: ["replace", "append", "prepend", "insert_before", "insert_after", "replace_text"],
      description: "replace the whole text, append or prepend to it, insert_before or insert_after anchor, or replace_text the anchor.",
    },
    anchor: { type: "string", description: "For insert_before, insert_after and replace_text: text already there." },
    value: { type: "string", description: "The text to write." },
  },
  required: ["field", "op", "value"],
  additionalProperties: false,
};

const PLAN_STEP: ObjectSchema = {
  type: "object",
  properties: {
    content: { type: "string", description: "The step." },
    status: { type: "string", enum: ["pending", "in_progress", "completed", "canceled"], description: "Where it stands." },
  },
  required: ["content", "status"],
  additionalProperties: false,
};

const SELECT_OPTION: ObjectSchema = {
  type: "object",
  properties: {
    label: { type: "string", description: "What the user sees." },
    value: { type: "string", description: "What comes back when the user picks it." },
  },
  required: ["label", "value"],
  additionalProperties: false,
};

const PLAN = {
  type: "array",
  items: PLAN_STEP,
  description: "The whole plan, replacing the old one, at most 50 steps.",
} as const;

const WORK_SIDE = {
  type: "string",
  enum: ["mine", "waiting", "unowned"],
  description:
    "Whose work: 'mine' is what the user owes, 'waiting' is what others owe the user, 'unowned' is work nobody owns.",
} as const;

const DUE_WINDOWS = {
  type: "string",
  description:
    "Due windows, comma-separated: overdue, today, this-week, next:N for the next N days, or none for work with no due day.",
} as const;

/* The fields a task is created with or changed to. An empty details or
 * labels clears it; every other field takes none to clear. */
const FIELDS = {
  details: {
    type: "string",
    description: "Plain-text details. An empty string clears them.",
  },
  status: {
    type: "string",
    enum: ["triage", "backlog", "todo", "in_progress", "done", "canceled"],
    description: "Where the task stands.",
  },
  priority: {
    type: "string",
    enum: ["none", "urgent", "high", "medium", "low"],
    description: "How urgent it is.",
  },
  owner: {
    type: "string",
    description:
      "me, nobody, or a person's name or id. Look people up with sona_people; Sona refuses a name that matches several.",
  },
  due: {
    type: "string",
    description: "The local day it is due: YYYY-MM-DD, today, tomorrow, or none.",
  },
  repeat: {
    type: "string",
    description:
      "How often it repeats: every monday, every 2 weeks, every weekday or daily; none stops it. Without due, a new task that repeats on named days is due on the next one.",
  },
  project: {
    type: "string",
    description: "A project's name or id from sona_project_list, or none.",
  },
  milestone: {
    type: "string",
    description: "A milestone id in the task's project from sona_milestone_list, or none.",
  },
  labels: {
    type: "string",
    description:
      "Every label the task should have, by name or id, comma-separated; an empty string removes them all. Unknown labels are refused, not created.",
  },
} as const;

function fieldFlags(input: ToolInput): string[] {
  return [
    ...cleared("--details", input, "details"),
    ...assigned("--status", text(input, "status")),
    ...assigned("--priority", text(input, "priority")),
    ...assigned("--owner", text(input, "owner")),
    ...assigned("--due", text(input, "due")),
    ...assigned("--repeat", text(input, "repeat")),
    ...assigned("--project", text(input, "project")),
    ...assigned("--milestone", text(input, "milestone")),
    ...cleared("--labels", input, "labels"),
  ];
}

function scopeFlags(input: ToolInput): string[] {
  const side = text(input, "side");
  if (side !== null && !["mine", "waiting", "unowned"].includes(side)) {
    throw new SonaInputError("side must be mine, waiting or unowned.");
  }
  return [
    ...(side === null ? [] : [`--${side}`]),
    ...assigned("--owner", text(input, "owner")),
    ...assigned("--project", text(input, "project")),
    ...assigned("--label", text(input, "label")),
    ...assigned("--priority", text(input, "priority")),
    ...assigned("--due-by", text(input, "due_by")),
    ...assigned("--due", text(input, "due")),
    ...assigned("--meeting", text(input, "meeting_id")),
    ...assigned("--search", text(input, "search")),
    ...assigned("--cycle", text(input, "cycle")),
  ];
}

/** `archive` and `restore`: the same arguments, opposite directions. */
function archiving(verb: "archive" | "restore", title: string, what: string): ToolDefinition {
  return {
    name: `sona_work_${verb}`,
    title,
    description: `${what} Tasks already that way are listed under skipped. dry_run:true shows the change without writing. ${WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: { tasks: TASKS, dry_run: DRY_RUN, operation_id: OPERATION_ID },
      required: ["tasks"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      verb,
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      ...tasks(input, "tasks"),
    ],
  };
}

/** A task write that takes tasks only. */
function onTasks(verb: "delete", title: string, what: string): ToolDefinition {
  return {
    name: `sona_work_${verb}`,
    title,
    description: `${what} Tasks already that way are listed under skipped. ${ORGANIZE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: { tasks: TASKS, dry_run: DRY_RUN, operation_id: OPERATION_ID },
      required: ["tasks"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      verb,
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      ...tasks(input, "tasks"),
    ],
  };
}

/** Subscribing to tasks, or following one project, saved view or note. */
function subscribing(verb: "subscribe" | "unsubscribe", title: string, what: string): ToolDefinition {
  return {
    name: `sona_work_${verb}`,
    title,
    description: `${what} Name tasks, or exactly one of project, view or note. What is already that way is listed under skipped. ${ORGANIZE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        tasks: TASKS,
        project: { type: "string", description: "A project, by name or id: its updates and status changes." },
        view: { type: "string", description: "A saved view, by name or id: tasks that join it, and tasks in it done or canceled." },
        note: { type: "string", description: "A note's id: an agent's edits to it." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const named = (["project", "view", "note"] as const).flatMap((key) => {
        const value = text(input, key);
        return value === null ? [] : [`--${key}=${value}`];
      });
      const hasTasks = text(input, "tasks") !== null;
      if (named.length + (hasTasks ? 1 : 0) !== 1) {
        throw new SonaInputError("Name tasks, or exactly one of project, view or note.");
      }
      return [
        "work",
        verb,
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        ...named,
        ...(hasTasks ? ["--", ...tasks(input, "tasks")] : []),
      ];
    },
  };
}

/** A read that takes nothing. */
function listing(name: string, verb: string, title: string, description: string): ToolDefinition {
  return {
    name,
    title,
    description,
    optIn: true,
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", verb, "--json"],
  };
}

/** The filters `updates` and `feed-save` share, each list one flag per value. */
function feedFilter(input: ToolInput): string[] {
  const each = (key: string, flagName: string) =>
    (text(input, key) ?? "")
      .split(",")
      .map((value) => value.trim())
      .filter((value) => value !== "")
      .map((value) => `${flagName}=${value}`);
  return [
    ...each("project", "--project"),
    ...each("initiative", "--initiative"),
    ...each("label", "--label"),
    ...each("health", "--health"),
    ...assigned("--since", text(input, "since")),
  ];
}

const VERSION = {
  type: "string",
  description: "A description version's id, from sona_work_description_versions.",
} as const;

const FAVORITE_TARGET = {
  kind: {
    type: "string",
    enum: ["task", "project", "view", "person", "cycle", "note"],
    description: "What target names.",
  },
  target: {
    type: "string",
    description:
      "A task's handle (S-12), number or id; a project's name or id; a saved view's name or id; a person's name, another name they go by, or id; a cycle (current, next or number); or a note's id.",
  },
} as const;

const FAVORITE_FOLDER = {
  type: "string",
  description: "A favorites folder's name or id, as sona_work_favorites lists it.",
} as const;

const FAVORITE_POSITION = {
  type: "integer",
  minimum: 1,
  description: "The place from 1: at the top, among folders and loose favorites, or inside the folder.",
} as const;

/** The flag that names one favorite, last on the command line. */
function favoriteNamed(input: ToolInput): string[] {
  const kind = text(input, "kind", true);
  const target = text(input, "target", true);
  if (kind === "task") return ["--", target];
  if (kind === "project" || kind === "view" || kind === "person" || kind === "cycle" || kind === "note") {
    return [`--${kind}=${target}`];
  }
  throw new SonaInputError("kind must be task, project, view, person, cycle or note.");
}

/** `favorite` and `unfavorite`: one task, project, saved view or person. */
function favoriting(verb: "favorite" | "unfavorite", title: string, what: string): ToolDefinition {
  return {
    name: `sona_work_${verb}`,
    title,
    description: `${what} ${ORGANIZE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: { ...FAVORITE_TARGET, dry_run: DRY_RUN, operation_id: OPERATION_ID },
      required: ["kind", "target"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      verb,
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      ...favoriteNamed(input),
    ],
  };
}

function favoriteFolderTools(): ToolDefinition[] {
  return [
    {
      name: "sona_work_favorite_folder_save",
      title: "Make, rename or move a Sona favorites folder",
      description: `Make a favorites folder (name, no folder), rename one (folder and name), or move one among the folders and loose favorites at the top (folder and position). A new folder goes last unless position says. Folders hold favorites, not other folders. ${ORGANIZE_WRITES}`,
      mutates: "changes",
      optIn: true,
      inputSchema: {
        type: "object",
        properties: {
          folder: { ...FAVORITE_FOLDER, description: "The folder to rename or move. Leave it out to make a new one." },
          name: { type: "string", description: "The folder's name." },
          position: FAVORITE_POSITION,
          dry_run: DRY_RUN,
          operation_id: OPERATION_ID,
        },
        additionalProperties: false,
      },
      argv: (input, agent) => {
        const folder = text(input, "folder");
        const name = text(input, "name");
        const position = count(input, "position");
        return [
          "work",
          "favorite-folder-save",
          ...(flag(input, "dry_run") ? ["--dry-run"] : []),
          ...writing(input, agent),
          "--json",
          ...assigned("--folder", folder),
          ...assigned("--name", name),
          ...assigned("--position", position),
        ];
      },
    },
    {
      name: "sona_work_favorite_folder_delete",
      title: "Delete a Sona favorites folder",
      description: `Delete a favorites folder. Its favorites stay, at the top where the folder was. ${ORGANIZE_WRITES}`,
      mutates: "destroys",
      optIn: true,
      inputSchema: {
        type: "object",
        properties: { folder: FAVORITE_FOLDER, dry_run: DRY_RUN, operation_id: OPERATION_ID },
        required: ["folder"],
        additionalProperties: false,
      },
      argv: (input, agent) => [
        "work",
        "favorite-folder-delete",
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        "--",
        text(input, "folder", true),
      ],
    },
    {
      name: "sona_work_favorite_move",
      title: "Move a Sona favorite",
      description: `Move one favorite into a folder (into), out of its folder to the top (top:true), or to another place where it is (position). Moving into a folder or to the top puts it last there unless position says. ${ORGANIZE_WRITES}`,
      mutates: "changes",
      optIn: true,
      inputSchema: {
        type: "object",
        properties: {
          ...FAVORITE_TARGET,
          into: { ...FAVORITE_FOLDER, description: "The folder it goes into." },
          top: { type: "boolean", description: "Take it out of its folder, to the top." },
          position: FAVORITE_POSITION,
          dry_run: DRY_RUN,
          operation_id: OPERATION_ID,
        },
        required: ["kind", "target"],
        additionalProperties: false,
      },
      argv: (input, agent) => {
        const into = text(input, "into");
        const top = flag(input, "top");
        const position = count(input, "position");
        return [
          "work",
          "favorite-move",
          ...(flag(input, "dry_run") ? ["--dry-run"] : []),
          ...writing(input, agent),
          "--json",
          ...assigned("--into", into),
          ...(top ? ["--top"] : []),
          ...assigned("--position", position),
          ...favoriteNamed(input),
        ];
      },
    },
  ];
}

function lifecycleTools(): ToolDefinition[] {
  return [
    onTasks(
      "delete",
      "Delete Sona tasks to the bin",
      "Move tasks to the bin: hidden from every list, restorable with sona_work_restore for 30 days, then deleted for good.",
    ),
    listing(
      "sona_work_bin",
      "bin",
      "Read Sona's task bin",
      "Read deleted tasks still in the bin, newest first, each with when it was deleted, when it is purged for good and the days left.",
    ),
    listing(
      "sona_work_archive_list",
      "archive-list",
      "Read Sona's archive",
      "Read the archive: archived tasks, and deleted tasks still in the bin with the days left before each is purged.",
    ),
    {
      name: "sona_work_description_versions",
      title: "Read a Sona task's description history",
      description:
        "Read a task's descriptions, newest first: each version's id, its text, who wrote it (you, Sona, an agent's name, or before for the text before any edit), when, and which is current.",
      optIn: true,
      inputSchema: {
        type: "object",
        properties: { task: TASK },
        required: ["task"],
        additionalProperties: false,
      },
      argv: (input) => ["work", "description-versions", "--json", "--", text(input, "task", true)],
    },
    {
      name: "sona_work_description_version",
      title: "Read one Sona description version",
      description: "Read one version of a task's description in full, with its task.",
      optIn: true,
      inputSchema: {
        type: "object",
        properties: { version: VERSION },
        required: ["version"],
        additionalProperties: false,
      },
      argv: (input) => ["work", "description-version", "--json", "--", text(input, "version", true)],
    },
    {
      name: "sona_work_description_restore",
      title: "Restore a Sona task's earlier description",
      description: `Put an earlier description back on its task. ${WRITES} While agents' changes wait for the user it is proposed: proposed:true.`,
      mutates: "changes",
      optIn: true,
      inputSchema: {
        type: "object",
        properties: { version: VERSION, dry_run: DRY_RUN, operation_id: OPERATION_ID },
        required: ["version"],
        additionalProperties: false,
      },
      argv: (input, agent) => [
        "work",
        "description-restore",
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        "--",
        text(input, "version", true),
      ],
    },
    favoriting(
      "favorite",
      "Favorite a Sona task, project, view or person",
      "Add a task, a project, a saved view or a person to the user's favorites, last at the top. Naming a person needs the conversations open.",
    ),
    favoriting(
      "unfavorite",
      "Unfavorite a Sona task, project, view or person",
      "Take a task, a project, a saved view or a person out of the user's favorites.",
    ),
    listing(
      "sona_work_favorites",
      "favorites",
      "Read Sona's favorites",
      "Read the user's favorites in the sidebar's order: tasks, projects, saved views and people (kind, id, name, handle for a task), and folders (kind folder, id, name) each holding its favorites in order.",
    ),
    ...favoriteFolderTools(),
    subscribing(
      "subscribe",
      "Subscribe to Sona tasks, or follow a project, view or note",
      "Subscribe the user to tasks: status changes, comments, mentions and assignments others make on them reach the inbox. Or follow a project (updates others post, status changes), a saved view (tasks that join it, tasks in it done or canceled) or a note (an agent's edits).",
    ),
    subscribing(
      "unsubscribe",
      "Unsubscribe from Sona tasks, or stop following",
      "Unsubscribe the user from tasks, or stop following a project, view or note.",
    ),
    listing(
      "sona_work_subscriptions",
      "subscriptions",
      "Read Sona task subscriptions and follows",
      "Read the tasks the user is subscribed to and why (subscribed, created, assigned or mentioned), and under follows the projects, saved views and notes followed (kind, id, name). Creating a task, being made its owner or being mentioned in a comment subscribes the user.",
    ),
    {
      name: "sona_work_inbox",
      title: "Read Sona's inbox",
      description:
        "Read the inbox, newest first, with the unread count: status changes, comments, mentions, assignments and other field changes (kind changed, with field) that Sona or agents made on tasks the user is subscribed to; an agent's question waiting for an answer (question, to holds it); a reminder firing (reminder, on a task or with subject a project, initiative or note) and open work the user owes coming due today (due); an automation run ending (automation, with automation name and error, task null when the run was about no task); a followed project's update or status change (project, field update or status), a task joining a followed view or done or canceled in it (view, field added, done or canceled), an agent editing a followed note (note); a followed task whose last open blocker is done or canceled (unblocked); what Sona closed or archived by itself (housekeeping, to holds the summary, task null for a day's housekeeping or the parent whose sub-tasks it canceled; undo with sona_housekeeping_undo); and the weekly project digest (digest, task null, with digest holding each project's status, latest update, tasks done and risks, as sona_work_digest shows). Each notice has priority true when it needs the user: mentions, assignments, questions, reminders and due work. The user's own changes never notify. Snoozed ones stay out until they wake, archived ones until asked for.",
      optIn: true,
      inputSchema: {
        type: "object",
        properties: {
          unread: { type: "boolean", description: "Only unread notifications." },
          snoozed: { type: "boolean", description: "Also snoozed ones that have not woken yet." },
          archived: { type: "boolean", description: "Also archived ones." },
          priority: {
            type: "boolean",
            description: "Only what needs the user: mentions, assignments, questions, reminders and work due today.",
          },
          kind: {
            type: "string",
            description:
              "Only these kinds, comma-separated: status, comment, mention, assigned, changed, reminder, due, automation, digest, question, project, view, note, housekeeping, unblocked.",
          },
          project: { type: "string", description: "Only notices about tasks in this project, or the project itself, by name or id." },
          task_priority: {
            type: "string",
            description: "Only notices about tasks of these priorities, comma-separated: urgent, high, medium, low, none.",
          },
          search: {
            type: "string",
            description: "Only notices whose task title, number, kind, project, view or comment text has this.",
          },
          group: {
            type: "string",
            enum: ["task"],
            description: "task: one row per task, with its latest change, a count and every notice id it stands for.",
          },
        },
        additionalProperties: false,
      },
      argv: (input) => [
        "work",
        "inbox",
        ...(flag(input, "unread") ? ["--unread"] : []),
        ...(flag(input, "snoozed") ? ["--snoozed"] : []),
        ...(flag(input, "archived") ? ["--archived"] : []),
        ...(flag(input, "priority") ? ["--priority"] : []),
        ...assigned("--kind", text(input, "kind")),
        ...assigned("--project", text(input, "project")),
        ...assigned("--task-priority", text(input, "task_priority")),
        ...assigned("--search", text(input, "search")),
        ...assigned("--group", text(input, "group")),
        "--json",
      ],
    },
    listing(
      "sona_work_inbox_settings",
      "inbox-settings",
      "Read Sona's inbox settings",
      "Read which notice kinds reach the inbox (inbox) and which also show a banner on the Mac (banner), and the quiet hours (HH:MM-HH:MM) when banners wait; null when off.",
    ),
    {
      name: "sona_work_inbox_settings_save",
      title: "Change Sona's inbox settings",
      description: `Change which notice kinds reach the inbox (kinds: every kind that should, comma-separated, or all; the rest are never posted), which show a banner on the Mac (banners: comma-separated, all or none), the quiet hours when banners wait (quiet_hours: HH:MM-HH:MM on the Mac's clock, or off), and whether the unread count shows on the Dock icon (dock_badge: true or false). Kinds: status, comment, mention, assigned, changed, reminder, due, automation, digest, question, project, view, note, housekeeping, unblocked. Name at least one. ${ORGANIZE_WRITES}`,
      mutates: "changes",
      optIn: true,
      inputSchema: {
        type: "object",
        properties: {
          kinds: { type: "string", description: "Kinds that reach the inbox, comma-separated, or all." },
          banners: { type: "string", description: "Kinds that show a banner, comma-separated, all or none." },
          quiet_hours: { type: "string", description: "HH:MM-HH:MM, such as 22:00-08:00, or off." },
          dock_badge: { type: "boolean", description: "Show the unread count on the Mac's Dock icon." },
          dry_run: DRY_RUN,
          operation_id: OPERATION_ID,
        },
        additionalProperties: false,
      },
      argv: (input, agent) => [
        "work",
        "inbox-settings-save",
        ...assigned("--kinds", text(input, "kinds")),
        ...assigned("--banners", text(input, "banners")),
        ...assigned("--quiet-hours", text(input, "quiet_hours")),
        ...(input.dock_badge === undefined ? [] : [`--dock-badge=${flag(input, "dock_badge")}`]),
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
      ],
    },
    {
      name: "sona_work_inbox_mark",
      title: "Mark Sona inbox notifications",
      description: `Mark notifications read or unread, archive or unarchive them, or snooze them until a day. notifications "all" with mark read marks every unread one; "all" with mark archive clears every read one. ${ORGANIZE_WRITES}`,
      mutates: "changes",
      optIn: true,
      inputSchema: {
        type: "object",
        properties: {
          notifications: {
            type: "string",
            description: 'Notification ids from sona_work_inbox, comma-separated, or "all": every unread one with mark read, every read one with mark archive.',
          },
          mark: {
            type: "string",
            enum: ["read", "unread", "archive", "unarchive", "snooze"],
            description: "What to do to them. snooze hides them until the until day.",
          },
          until: { type: "string", description: "For snooze: YYYY-MM-DD, tomorrow, or none to wake it now." },
          dry_run: DRY_RUN,
          operation_id: OPERATION_ID,
        },
        required: ["notifications", "mark"],
        additionalProperties: false,
      },
      argv: (input, agent) => {
        const every = text(input, "notifications", true).trim().toLowerCase() === "all";
        return [
          "work",
          "inbox-mark",
          `--mark=${text(input, "mark", true)}`,
          ...assigned("--until", text(input, "until")),
          ...(every ? ["--all"] : []),
          ...(flag(input, "dry_run") ? ["--dry-run"] : []),
          ...writing(input, agent),
          "--json",
          ...(every ? [] : ["--", ...tasks(input, "notifications")]),
        ];
      },
    },
    {
      name: "sona_work_digest",
      title: "Post Sona's weekly project digest",
      description: `The weekly project digest over the last seven days: for each planned, active or paused project its status, percent done, latest update (health and the start of its text), the tasks done in the week, and its risks (the update says at risk or off track, target passed, finishing after the target at its current pace, overdue tasks, a late milestone, no recent update). Posts it to the inbox now; dry_run:true only shows it. Sona also posts one on its own each week on the day Settings names (sona_setting project-digest, project-digest-day). Work from meetings kept on this Mac is left out. ${ORGANIZE_WRITES}`,
      mutates: "changes",
      optIn: true,
      inputSchema: {
        type: "object",
        properties: {
          dry_run: DRY_RUN,
          operation_id: OPERATION_ID,
        },
        additionalProperties: false,
      },
      argv: (input, agent) => [
        "work",
        "digest",
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
      ],
    },
  ];
}

/** `relate` and `unrelate`: one link between two tasks. */
function linking(verb: "relate" | "unrelate", title: string, what: string): ToolDefinition {
  return {
    name: `sona_work_${verb}`,
    title,
    description: `${what} task blocks other, task blocked_by other, or task related other. ${WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        task: TASK,
        link: {
          type: "string",
          enum: ["blocks", "blocked_by", "related"],
          description: "How task stands to other.",
        },
        other: TASK,
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["task", "link", "other"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      verb,
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "task", true),
      text(input, "link", true),
      text(input, "other", true),
    ],
  };
}

const SHARE_PAGE_PROPERTIES = {
  meeting_id: MEETING_ID,
  include: {
    type: "string",
    description:
      "Sections, comma-separated: title, summary, action_items, decisions, notes, transcript, audio. Omit for title, summary, action_items, decisions.",
  },
  speakers: {
    type: "string",
    enum: ["names", "numbered"],
    description:
      "names shows speaker names in the transcript; numbered shows Speaker 1, Speaker 2. Names written inside the summary or notes stay as written.",
  },
  expires: {
    type: "string",
    enum: ["1d", "7d", "30d", "never"],
    description: "When the page would stop working. Defaults to never.",
  },
  for_person: {
    type: "string",
    description:
      "Share the page for one person only: the action items keep only his and the page reads 'For <name>' under its title.",
  },
} satisfies Record<string, ToolProperty>;

/** The page a meeting would publish to the user's site: shown, or kept as a
 * draft for the user. Neither publishes; only the user's Share click or a
 * --confirm typed in a terminal does. */
function sharePage(save: boolean): ToolDefinition {
  const argv = (input: ToolInput, agent?: string): string[] => [
    "share-preview",
    ...assigned("--include", text(input, "include")),
    ...assigned("--speakers", text(input, "speakers")),
    ...assigned("--expires", text(input, "expires")),
    ...assigned("--for", text(input, "for_person")),
    ...(save ? ["--save", ...assigned("--agent", agent ?? null)] : []),
    "--json",
    "--",
    text(input, "meeting_id", true),
  ];
  const inputSchema = {
    type: "object",
    properties: SHARE_PAGE_PROPERTIES,
    required: ["meeting_id"],
    additionalProperties: false,
  } as const;
  return save
    ? {
        name: "sona_share_prepare",
        title: "Prepare a meeting page for the user to share",
        description:
          "Save the page a meeting would publish to the user's site as a draft the user sees under Shared in Sona, marked as prepared by you. It does not publish: nothing goes online until the user checks it and presses Share in Sona, and this server has no way to publish. Returns the draft, the page it makes and sharing checks flagging things like phone numbers, emails and people not in the meeting. Requires Settings > Agents > External access and External mutations.",
        mutates: "changes",
        inputSchema,
        argv,
      }
    : {
        name: "sona_share_preview",
        title: "Preview a shared meeting page",
        description:
          "Build the exact page a meeting would publish to the user's site, without publishing or saving anything: title, summary, action items and decisions by default; notes, transcript and audio only when include names them. Returns the page JSON, its size, the sections it holds and sharing checks flagging things like phone numbers, emails and people not in the meeting. Requires Settings > Agents > External access.",
        inputSchema,
        argv,
      };
}

const DAY = {
  type: "string",
  description: "A local day: YYYY-MM-DD, today or tomorrow. Today unless told.",
} as const;

const LOOP_ID = {
  type: "string",
  description:
    "The loop's own address, as it appears in a sona://loop/<id> link or in the id field of a sona_action_items row.",
} as const;

const NOTE_ID = {
  type: "string",
  description: "A note's id, as sona_search with scope notes returns it.",
} as const;

const ORGANIZE_WRITES =
  "This changes the user's Sona tasks. It needs Settings > Agents > External access and External mutations, and Agents' changes set to Apply: with access or mutations off Sona refuses with consent_required, and while agents' changes wait for the user it refuses with invalid_request naming the setting. Nothing is proposed for later. dry_run:true shows the result without writing. Repeating an operation_id answers replayed:true.";

const LOOP_WRITES = `${ORGANIZE_WRITES} The meeting's history names the user as the one who changed the loop.`;

const PEOPLE_WRITES =
  "This changes the user's Sona people. It needs Settings > Agents > External access and External mutations, and Agents' changes set to Apply: with access or mutations off Sona refuses with consent_required, and while agents' changes wait for the user it refuses with invalid_request naming the setting. Meetings kept on this Mac answer not_found, and a person in one is left alone. dry_run:true shows the result without writing. Repeating an operation_id answers replayed:true.";

const NOTE_WRITES =
  "This changes the user's Sona notes, nothing else. It needs Settings > Agents > External access and External mutations, and Agents' changes set to Apply: with access or mutations off Sona refuses with consent_required, and while agents' changes wait for the user it refuses with invalid_request naming the setting. dry_run:true shows the result without writing.";

const DOCUMENT_WRITES =
  "This changes the user's Sona documents, nothing else. It needs Settings > Agents > External access and External mutations, and Agents' changes set to Apply: with access or mutations off Sona refuses with consent_required, and while agents' changes wait for the user it refuses with invalid_request naming the setting. dry_run:true shows the result without writing.";

const DOCUMENT_OPERATION =
  "A UUID naming this change so a retry cannot apply it twice: the same id answers the first result with replayed:true. Left out, each call is new.";

const NOTE_OPERATION =
  "A UUID naming this change so a retry cannot apply it twice: the same id with the same request answers the first note with replayed:true. Left out, each call is new.";

const AGENT_LOOP_WRITES =
  "This changes the user's saved automations in Sona, nothing else. It needs Settings > Agents > External access and External mutations; with either off Sona refuses with consent_required and names the setting. dry_run:true shows the result without writing.";

const AGENT_LOOP_KIND =
  "An automation is a saved agent workflow: when its trigger fires, the running Sona app has its in-app agent carry out the automation's prompt, using only the tools on the automation's list. With sona_work_create or sona_work_update on the list it may propose new tasks or changes to tasks; they wait in Triage for the user and are never applied by the run. With sona_scratchpad_update_body, sona_project_save or sona_project_update_save it may propose an addition to a note, a project description or a project update; they wait in sona_doc_proposal_list. It is not a meeting commitment loop (sona_loop_resolve, sona_meeting_loop_*).";

const AGENT_LOOP = {
  type: "string",
  description: "An automation's name or id, from sona_automation_list.",
} as const;

const GUIDANCE_WRITES =
  "This changes the user's standing guidance in Sona, nothing else. It needs Settings > Agents > External access and External mutations; with either off Sona refuses with consent_required and names the setting. dry_run:true shows the result without writing.";

/** The guidance text; empty is an answer, it clears the guidance. */
function guidanceText(input: ToolInput): string {
  const value = input.text;
  if (value === undefined || value === null) {
    throw new SonaInputError("text is required. Pass an empty string to clear it.");
  }
  const parsed = z.string().safeParse(value);
  if (!parsed.success) throw new SonaInputError("text must be a string.");
  return parsed.data;
}

function onAgentLoop(
  verb: "run" | "enable" | "disable" | "delete",
  title: string,
  what: string,
  access: { readonly mutates: "changes" | "destroys"; readonly optIn?: true },
): ToolDefinition {
  return {
    name: `sona_automation_${verb}`,
    title,
    description: `${what} ${AGENT_LOOP_KIND} ${AGENT_LOOP_WRITES}`,
    ...access,
    inputSchema: {
      type: "object",
      properties: { automation: AGENT_LOOP, dry_run: DRY_RUN, operation_id: OPERATION_ID },
      required: ["automation"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      `automation-${verb}`,
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "automation", true),
    ],
  };
}

const TRIAGE_AUTO_KIND =
  "Triage sorts new tasks by itself: rules run first, then, for the fields sona_setting triage-auto-apply names, Sona's own suggestions once every one of at least three similar tasks agrees. It fills only empty fields, as Sona's change, and each fill can be undone with sona_triage_undo.";

const TRIAGE_AUTO_WRITES =
  "Needs Settings > Agents > External access and External mutations; with either off Sona refuses with consent_required and names the setting. dry_run:true shows the result without writing.";

function triageById(
  name: string,
  verb: "triage-rule-delete" | "triage-undo" | "housekeeping-undo",
  title: string,
  what: string,
  mutates: "changes" | "destroys",
): ToolDefinition {
  return {
    name,
    title,
    description: `${what} ${TRIAGE_AUTO_WRITES}`,
    mutates,
    inputSchema: {
      type: "object",
      properties: {
        id: { type: "string", description: "The id." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      verb,
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "id", true),
    ],
  };
}

function actionAside(verb: "dismiss" | "restore", title: string, what: string): ToolDefinition {
  return {
    name: `sona_planning_${verb}_action`,
    title,
    description: `${what} ${ORGANIZE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: { loop_id: LOOP_ID, dry_run: DRY_RUN, operation_id: OPERATION_ID },
      required: ["loop_id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      `action-${verb}`,
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "loop_id", true),
    ],
  };
}

const SETTING_KEYS = [
  "push-to-talk",
  "audio-feedback",
  "audio-feedback-volume",
  "sound-theme",
  "playback-while-recording",
  "meeting-words",
  "quiet-speech",
  "command-mode",
  "command-answers-in-chat",
  "overlay",
  "hud-pill",
  "hud-pill-position",
  "dictation-languages",
  "microphones",
  "translate-to-english",
  "english-spelling",
  "app-language",
  "theme",
  "appearance-material",
  "log-level",
  "debug-mode",
  "experimental",
  "update-check",
  "whats-new",
  "cleanup",
  "cleanup-provider",
  "cleanup-model",
  "cleanup-base-url",
  "evening-digest",
  "evening-digest-time",
  "snippets",
  "text-replacements",
  "spoken-edits",
  "spoken-send",
  "spoken-send-keyword",
  "emoji",
  "mode",
  "dictation-prompt",
  "keyword-trackers",
  "auto-close-parents",
  "close-subtasks-with-parent",
  "start-parent-with-subtask",
  "project-digest",
  "project-digest-day",
  "auto-close-stale-days",
  "auto-archive-days",
  "triage-auto-apply",
  "meeting-prep",
] as const;

const SETTINGS_WRITES =
  "Needs Sona's outside changes allowed, and obeys its Apply or Suggest setting. A running Sona follows the change within a second, as if it were made in Settings.";

const SETTINGS_OPERATION_ID = {
  type: "string",
  description:
    "A UUID naming this change so a retry cannot apply it twice. Left out, each call is a new change.",
} as const;

const MODE_ID = { type: "string", description: "A mode's id, from sona_settings under modes." } as const;

const SETTINGS_STORE_WRITES =
  "Needs Sona's outside changes allowed, and obeys its Apply or Suggest setting. A meeting kept on this Mac answers not_found.";

/** What every settings write ends with before its own arguments. */
function settingsWrite(verb: string, input: ToolInput, agent: string | undefined): string[] {
  return [
    "work",
    verb,
    ...(flag(input, "dry_run") ? ["--dry-run"] : []),
    ...assigned("--operation-id", text(input, "operation_id")),
    ...assigned("--agent", agent ?? null),
    "--json",
  ];
}

const GATED_WRITES =
  "It needs Settings > Agents > External access and External mutations, and Agents' changes set to Apply: with access or mutations off Sona refuses with consent_required, and while agents' changes wait for the user it refuses with invalid_request naming the setting. dry_run:true shows the result without writing.";
const APPLIED_WRITES = `${GATED_WRITES} Repeating an operation_id, or asking for what is already so, answers replayed:true.`;
const LIBRARY_WRITES = `A meeting kept on this Mac answers not_found. ${APPLIED_WRITES}`;

const FOLDER = { type: "string", description: "The folder, by name or by id from sona_meeting_folders." } as const;
const SPEAKER = { type: "string", description: "The speaker as the transcript names them (\"Speaker 2\"), or their speaker_id from sona_meeting_get." } as const;
const LINE_ID = { type: "string", description: "The line's segment_id from sona_transcript." } as const;
const CORRECTION_ID = { type: "string", description: "The correction's id from sona_transcript_corrections." } as const;
const DICTATION_ID = { type: "integer", description: "The dictation's id from sona_dictations." } as const;
const CORRECTION_FIELDS = {
  kind: { type: "string", enum: ["phrase", "name", "term", "dialect", "code-switching"], description: "What sort of correction it is. phrase unless set." },
  context: { type: "string", enum: ["person", "conversation"], description: "person: wherever this person says it. conversation: only in the meeting the line is from. Dialect and code-switching need conversation or around." },
  around: { type: "string", description: "Apply it only where the line also says this phrase. Not with context." },
} as const;

function correctionFlags(input: ToolInput): string[] {
  return [
    ...assigned("--heard", text(input, "heard")),
    ...assigned("--fix", text(input, "fix")),
    ...assigned("--kind", text(input, "kind")),
    ...assigned("--context", text(input, "context")),
    ...assigned("--around", text(input, "around")),
  ];
}

function dictationId(input: ToolInput): string {
  const id = count(input, "dictation_id");
  if (id === null) throw new SonaInputError("dictation_id is required.");
  return id;
}
const MEETING_NOTE_ID = { type: "string", description: "The note's id from sona_meeting_notes." } as const;
const SNAPSHOT_ID = { type: "string", description: "The snapshot's id from sona_meeting_snapshots." } as const;
const PLAN_ID = { type: "string", description: "The plan's id from sona_meeting_heard_plans." } as const;
const OUT = { type: "string", description: "Absolute path of the file to write; Sona replaces it whole." } as const;
const TRASH_ID = { type: "string", description: "The trash entry's id from sona_meeting_trash, or the trash_id sona_meeting_delete answered." } as const;

/** A meeting write: the meeting first, then what the verb names after it. */
function meetingWrite(
  name: string,
  title: string,
  description: string,
  mutates: "changes" | "destroys",
  verb: string,
  properties: Record<string, ToolProperty>,
  required: readonly string[],
  flags: (input: ToolInput) => string[],
  positional: (input: ToolInput) => string[],
  rules = LIBRARY_WRITES,
): ToolDefinition {
  return {
    name,
    title,
    description: `${description} ${rules}`,
    mutates,
    optIn: true,
    inputSchema: {
      type: "object",
      properties: { ...properties, dry_run: DRY_RUN, operation_id: OPERATION_ID },
      required,
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      verb,
      ...flags(input),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      ...positional(input),
    ],
  };
}

/** A meeting read: plain flags, then the values the verb names. */
function meetingRead(
  name: string,
  title: string,
  description: string,
  verb: string,
  properties: Record<string, ToolProperty>,
  required: readonly string[],
  flags: (input: ToolInput) => string[],
  positional: (input: ToolInput) => string[],
): ToolDefinition {
  return {
    name,
    title,
    description,
    inputSchema: { type: "object", properties, required, additionalProperties: false },
    argv: (input) => ["work", verb, ...flags(input), "--json", "--", ...positional(input)],
  };
}

const none = (): string[] => [];
const meetingOnly = (input: ToolInput): string[] => [text(input, "meeting_id", true)];

/** An optional list, one `--flag=value` argument per entry. */
function each(name: string, input: ToolInput, key: string): string[] {
  const value = input[key];
  return value === undefined || value === null ? [] : strings(input, key).map((entry) => `${name}=${entry}`);
}

/** A coordinate in degrees, as `--lat` and `--lon` take it. Sona bounds it. */
function degrees(name: string, input: ToolInput, key: string): string[] {
  const value = input[key];
  if (value === undefined || value === null) return [];
  const parsed = z.number().safeParse(value);
  if (!parsed.success) throw new SonaInputError(`${key} must be a number of degrees.`);
  return [`${name}=${parsed.data}`];
}

function meetingLibraryTools(): ToolDefinition[] {
  return [
    meetingRead(
      "sona_meeting_folders",
      "List Sona's meeting folders",
      "List the folders meetings are filed in, as the meetings list's folder chips show them: each one's id, name and how many meetings it holds, and the notes template and saved prompts (prompt_ids) it gives the meetings filed in it.",
      "folders",
      {},
      [],
      none,
      none,
    ),
    meetingRead(
      "sona_meeting_notes",
      "Read a Sona meeting's notes",
      "Read one meeting's notes: the notes Sona wrote, the user's own notes, the notes typed against moments in the recording with their ids, and the action items numbered as sona_meeting_action_done takes them, each with whether it is done.",
      "meeting-notes",
      { meeting_id: MEETING_ID },
      ["meeting_id"],
      none,
      meetingOnly,
    ),
    meetingRead(
      "sona_meeting_snapshots",
      "List a Sona meeting's screen snapshots",
      "List the screen snapshots kept during one meeting, oldest first, with each one's id, the moment it was taken and the text read from it.",
      "snapshots",
      { meeting_id: MEETING_ID },
      ["meeting_id"],
      none,
      meetingOnly,
    ),
    meetingRead(
      "sona_meeting_heard_plans",
      "List the plans Sona heard in a meeting",
      "List the plans Sona heard someone make in one meeting, with each plan's id, title, time, people, place, and whether it is already on the calendar or was set aside.",
      "heard-plans",
      { meeting_id: MEETING_ID },
      ["meeting_id"],
      none,
      meetingOnly,
    ),
    meetingRead(
      "sona_meeting_live_doc",
      "Read the doc Sona kept from a meeting",
      "Read the doc a meeting kept once its recording stopped, the one the meeting page shows: each point with its id, text, heading, whether it is checked off, whether the user wrote or changed it, and when it was first said. Empty when the meeting had no doc.",
      "live-doc",
      { meeting_id: MEETING_ID },
      ["meeting_id"],
      none,
      meetingOnly,
    ),
    meetingRead(
      "sona_said_search",
      "Search what the user said in meetings",
      "Find the lines the user said across meetings that contain query, newest first, each with its meeting and moment.",
      "said",
      { query: { type: "string", description: "Words the line contains." }, limit: LIMIT },
      ["query"],
      (input) => assigned("--limit", count(input, "limit")),
      (input) => [text(input, "query", true)],
    ),
    meetingRead(
      "sona_screen_text_search",
      "Search text Sona read off the screen in meetings",
      "Find the screen snapshots whose text contains query, newest first, each with its meeting and moment.",
      "screen-text",
      { query: { type: "string", description: "Words the screen text contains." }, limit: LIMIT },
      ["query"],
      (input) => assigned("--limit", count(input, "limit")),
      (input) => [text(input, "query", true)],
    ),
    meetingRead(
      "sona_meeting_search",
      "Search inside one Sona meeting",
      "Find where query comes up in one meeting, as the search box in an open meeting does: transcript lines, notes and screen text, each with its moment.",
      "meeting-search",
      { meeting_id: MEETING_ID, query: { type: "string", description: "Words to find." }, limit: LIMIT },
      ["meeting_id", "query"],
      (input) => assigned("--limit", count(input, "limit")),
      (input) => [text(input, "meeting_id", true), text(input, "query", true)],
    ),
    meetingRead(
      "sona_meeting_ledger",
      "Read a Sona meeting's ledger page",
      "The meeting's ledger as one HTML page, the page the app saves.",
      "meeting-ledger",
      { meeting_id: MEETING_ID },
      ["meeting_id"],
      none,
      meetingOnly,
    ),
    meetingRead(
      "sona_meetings_csv",
      "Every Sona meeting as CSV",
      "Every meeting as one CSV, as the app's Export all does, leaving out meetings kept on this Mac.",
      "meetings-csv",
      {},
      [],
      none,
      none,
    ),
    meetingWrite(
      "sona_meeting_export",
      "Export a Sona meeting to a file",
      "Write one meeting's notes and transcript to out as Markdown or JSON, with its pictures beside the file, as the app's Export does.",
      "changes",
      "meeting-export",
      { meeting_id: MEETING_ID, format: { type: "string", enum: ["markdown", "json"], description: "Markdown unless json." }, out: OUT },
      ["meeting_id", "out"],
      (input) => [...assigned("--format", text(input, "format")), ...assigned("--out", text(input, "out", true))],
      meetingOnly,
    ),
    meetingWrite(
      "sona_meeting_rename",
      "Rename a Sona meeting",
      "Give one meeting a new title.",
      "changes",
      "meeting-rename",
      { meeting_id: MEETING_ID, title: { type: "string", description: "The new title." } },
      ["meeting_id", "title"],
      none,
      (input) => [text(input, "meeting_id", true), text(input, "title", true)],
    ),
    meetingWrite(
      "sona_meeting_delete",
      "Move a Sona meeting to the trash",
      "Move one meeting to the trash, where Sona keeps it 30 days. The answer's trash_id brings it back with sona_meeting_restore.",
      "destroys",
      "meeting-delete",
      { meeting_id: MEETING_ID },
      ["meeting_id"],
      none,
      meetingOnly,
    ),
    meetingRead(
      "sona_meeting_trash",
      "List Sona's meeting trash",
      "List the meetings in the trash, as the app's Trash shows them: each entry's id, title, when it was deleted, and when Sona deletes it for good (null for one a retention setting removed). Meetings kept on this Mac are left out.",
      "meeting-trash",
      {},
      [],
      none,
      none,
    ),
    meetingWrite(
      "sona_meeting_restore",
      "Restore a Sona meeting from the trash",
      "Put one trashed meeting back where it was, filed in its folders again. The answer names the meeting_id.",
      "changes",
      "meeting-restore",
      { trash_id: TRASH_ID },
      ["trash_id"],
      none,
      (input) => [text(input, "trash_id", true)],
    ),
    meetingWrite(
      "sona_meeting_delete_forever",
      "Delete a trashed Sona meeting for good",
      "Delete one trashed meeting and its audio for good, before its 30 days are up. Nothing brings it back.",
      "destroys",
      "meeting-delete-forever",
      { trash_id: TRASH_ID },
      ["trash_id"],
      none,
      (input) => [text(input, "trash_id", true)],
    ),
    meetingWrite(
      "sona_meeting_folder_new",
      "Make a Sona meeting folder",
      "Make a folder to file meetings in.",
      "changes",
      "folder-new",
      { name: { type: "string", description: "The folder's name." } },
      ["name"],
      none,
      (input) => [text(input, "name", true)],
    ),
    meetingWrite(
      "sona_meeting_folder_rename",
      "Rename a Sona meeting folder",
      "Give a folder a new name.",
      "changes",
      "folder-rename",
      { folder: FOLDER, name: { type: "string", description: "The new name." } },
      ["folder", "name"],
      none,
      (input) => [text(input, "folder", true), text(input, "name", true)],
    ),
    meetingWrite(
      "sona_meeting_folder_delete",
      "Delete a Sona meeting folder",
      "Delete a folder. The meetings in it stay; only the folder and their filing in it are gone, which no tool brings back.",
      "destroys",
      "folder-delete",
      { folder: FOLDER },
      ["folder"],
      none,
      (input) => [text(input, "folder", true)],
    ),
    ...(["add", "remove"] as const).map((way) =>
      meetingWrite(
        way === "add" ? "sona_meeting_file" : "sona_meeting_unfile",
        way === "add" ? "File a Sona meeting in a folder" : "Take a Sona meeting out of a folder",
        way === "add" ? "File one meeting in a folder." : "Take one meeting out of a folder; the meeting stays.",
        "changes",
        `folder-${way}`,
        { meeting_id: MEETING_ID, folder: FOLDER },
        ["meeting_id", "folder"],
        (input) => assigned("--folder", text(input, "folder", true)),
        meetingOnly,
      ),
    ),
    meetingWrite(
      "sona_meeting_note_add",
      "Add a note to a Sona meeting",
      "Add a note to one meeting, pinned to a moment in the recording when at_seconds is given.",
      "changes",
      "meeting-note-add",
      { meeting_id: MEETING_ID, text: { type: "string", description: "The note." }, at_seconds: { type: "integer", minimum: 0, description: "Seconds into the recording the note is about." } },
      ["meeting_id", "text"],
      (input) => assigned("--at", count(input, "at_seconds")),
      (input) => [text(input, "meeting_id", true), text(input, "text", true)],
    ),
    meetingWrite(
      "sona_meeting_note_edit",
      "Change a note on a Sona meeting",
      "Replace the text of one note on a meeting.",
      "changes",
      "meeting-note-edit",
      { meeting_id: MEETING_ID, note_id: MEETING_NOTE_ID, text: { type: "string", description: "The note's new text." } },
      ["meeting_id", "note_id", "text"],
      none,
      (input) => [text(input, "meeting_id", true), text(input, "note_id", true), text(input, "text", true)],
    ),
    meetingWrite(
      "sona_meeting_note_delete",
      "Delete a note from a Sona meeting",
      "Delete one note from a meeting. No tool brings it back.",
      "destroys",
      "meeting-note-delete",
      { meeting_id: MEETING_ID, note_id: MEETING_NOTE_ID },
      ["meeting_id", "note_id"],
      none,
      (input) => [text(input, "meeting_id", true), text(input, "note_id", true)],
    ),
    meetingWrite(
      "sona_meeting_my_notes",
      "Replace the user's own notes on a Sona meeting",
      "Replace the user's own notes on one meeting with text. What was there before is gone; read it with sona_meeting_notes first and keep what should stay.",
      "destroys",
      "my-notes",
      { meeting_id: MEETING_ID, text: { type: "string", description: "The notes, whole." } },
      ["meeting_id", "text"],
      none,
      (input) => [text(input, "meeting_id", true), text(input, "text", true)],
    ),
    meetingWrite(
      "sona_meeting_action_done",
      "Tick an action item in a Sona meeting",
      "Mark one of a meeting's action items done, or with undo:true not done. number is the item's number from sona_meeting_notes.",
      "changes",
      "action-done",
      { meeting_id: MEETING_ID, number: { type: "integer", minimum: 1, description: "The action item's number." }, undo: { type: "boolean", description: "Mark it not done." } },
      ["meeting_id", "number"],
      (input) => (flag(input, "undo") ? ["--undo"] : []),
      (input) => [text(input, "meeting_id", true), requiredCount(input, "number")],
    ),
    meetingWrite(
      "sona_meeting_snapshot_delete",
      "Delete a screen snapshot from a Sona meeting",
      "Delete one screen snapshot and the text read from it. No tool brings it back.",
      "destroys",
      "snapshot-delete",
      { meeting_id: MEETING_ID, snapshot_id: SNAPSHOT_ID },
      ["meeting_id", "snapshot_id"],
      none,
      (input) => [text(input, "meeting_id", true), text(input, "snapshot_id", true)],
    ),
    meetingWrite(
      "sona_heard_plan_edit",
      "Correct a plan Sona heard in a meeting",
      "Correct a heard plan's title, time, people or place before the user adds it to the calendar. Fields left out stay as they are; an empty place clears it. A plan already on the calendar answers conflict. start and end take milliseconds since the epoch, RFC 3339, or a local YYYY-MM-DD HH:MM.",
      "changes",
      "heard-plan-edit",
      {
        plan_id: PLAN_ID,
        title: { type: "string", description: "The plan's title." },
        start: { type: "string", description: "When it starts." },
        end: { type: "string", description: "When it ends." },
        people: { type: "array", items: { type: "string" }, description: "Who it is with, every name; an empty list clears them." },
        place: { type: "string", description: "Where it is." },
      },
      ["plan_id"],
      (input) => [
        ...assigned("--title", text(input, "title")),
        ...assigned("--start", text(input, "start")),
        ...assigned("--end", text(input, "end")),
        ...(input.people === undefined || input.people === null ? [] : [`--people=${people(input)}`]),
        ...cleared("--place", input, "place"),
      ],
      (input) => [text(input, "plan_id", true)],
    ),
    meetingWrite(
      "sona_heard_plan_not_now",
      "Set aside a plan Sona heard in a meeting",
      "Set a heard plan aside, as Not now does, so Sona stops offering it.",
      "changes",
      "heard-plan-not-now",
      { plan_id: PLAN_ID },
      ["plan_id"],
      none,
      (input) => [text(input, "plan_id", true)],
    ),
    meetingWrite(
      "sona_speaker_rename",
      "Rename a speaker in a Sona meeting",
      "Change the name one speaker goes by in a meeting's transcript, as the transcript's speaker menu does. Their voice samples stay.",
      "changes",
      "speaker-rename",
      { meeting_id: MEETING_ID, speaker: SPEAKER, name: { type: "string", description: "The name the transcript shows from now on." } },
      ["meeting_id", "speaker", "name"],
      none,
      (input) => [text(input, "meeting_id", true), text(input, "speaker", true), text(input, "name", true)],
    ),
    meetingWrite(
      "sona_speaker_merge",
      "Merge two speakers in a Sona meeting",
      "Move every line of speaker into into, as the transcript's Merge does. Voice samples kept from speaker are deleted and the merge cannot be undone here.",
      "destroys",
      "speaker-merge",
      { meeting_id: MEETING_ID, speaker: SPEAKER, into: SPEAKER },
      ["meeting_id", "speaker", "into"],
      (input) => assigned("--into", text(input, "into", true)),
      (input) => [text(input, "meeting_id", true), text(input, "speaker", true)],
    ),
    meetingWrite(
      "sona_transcript_line_edit",
      "Change a line of a Sona meeting's transcript",
      "Replace the words of one transcript line, as editing a line in the transcript does. The words the transcriber heard stay in Sona's history.",
      "changes",
      "line-edit",
      { meeting_id: MEETING_ID, line_id: LINE_ID, text: { type: "string", description: "The words the line should read." } },
      ["meeting_id", "line_id", "text"],
      none,
      (input) => [text(input, "meeting_id", true), text(input, "line_id", true), text(input, "text", true)],
    ),
    meetingRead(
      "sona_transcript_corrections",
      "List a person's transcript corrections",
      "List the corrections Sona applies to how one person's words are heard, as Transcript corrections on their page shows: each one's id, the words heard and said, its kind, where it applies and whether it is paused. Corrections taught in meetings kept on this Mac are left out.",
      "corrections",
      { person: PERSON },
      ["person"],
      none,
      (input) => [text(input, "person", true)],
    ),
    meetingWrite(
      "sona_transcript_correction_add",
      "Teach Sona a transcript correction",
      "Teach a correction from one transcript line, as Fix how this was heard does: heard is the words the transcriber wrote in the line, fix the words the person said. The line's speaker must already be a confirmed person; the correction is theirs.",
      "changes",
      "correction-add",
      {
        meeting_id: MEETING_ID,
        line_id: LINE_ID,
        heard: { type: "string", description: "The words as they appear in the line." },
        fix: { type: "string", description: "The words the person said." },
        ...CORRECTION_FIELDS,
      },
      ["meeting_id", "line_id", "heard", "fix"],
      correctionFlags,
      (input) => [text(input, "meeting_id", true), text(input, "line_id", true)],
    ),
    meetingWrite(
      "sona_transcript_correction_edit",
      "Change a transcript correction",
      "Change, pause or resume one of a person's transcript corrections. Fields left out keep their value; enabled:false pauses it and enabled:true resumes it.",
      "changes",
      "correction-edit",
      {
        person: PERSON,
        correction_id: CORRECTION_ID,
        heard: { type: "string", description: "The words heard." },
        fix: { type: "string", description: "The words said." },
        ...CORRECTION_FIELDS,
        enabled: { type: "boolean", description: "false pauses it; true resumes it." },
      },
      ["person", "correction_id"],
      (input) => {
        const unset = input.enabled === undefined || input.enabled === null;
        const toggled = unset ? [] : [flag(input, "enabled") ? "--resume" : "--pause"];
        return [...correctionFlags(input), ...toggled];
      },
      (input) => [text(input, "person", true), text(input, "correction_id", true)],
    ),
    meetingWrite(
      "sona_transcript_correction_remove",
      "Delete a transcript correction",
      "Delete one of a person's transcript corrections. Lines it changed read as heard again.",
      "destroys",
      "correction-remove",
      { person: PERSON, correction_id: CORRECTION_ID },
      ["person", "correction_id"],
      none,
      (input) => [text(input, "person", true), text(input, "correction_id", true)],
    ),
    meetingRead(
      "sona_dictations",
      "List the user's Sona dictations",
      "List dictation history newest first, as the Library shows it: each entry's id, time, title, the finished words and the words heard. search narrows it to entries whose words match. next_before, when present, is the before for the next page. It needs Settings > Agents > External access, the same grant sona_search needs for dictations.",
      "dictations",
      {
        search: { type: "string", description: "Words the dictation contains; at least two characters." },
        limit: { ...LIMIT, description: "How many entries to return. Sona defaults to 20 and caps at 100." },
        before: { type: "integer", description: "Only entries older than this id: the next_before of the previous page." },
      },
      [],
      (input) => [
        ...assigned("--search", text(input, "search")),
        ...assigned("--limit", count(input, "limit")),
        ...assigned("--before", count(input, "before")),
      ],
      none,
    ),
    meetingWrite(
      "sona_dictation_save",
      "Keep or unkeep a Sona dictation",
      "Keep a dictation entry, as the Library's save button does, or stop keeping it with saved:false.",
      "changes",
      "dictation-save",
      { dictation_id: DICTATION_ID, saved: { type: "boolean", description: "false stops keeping it. true unless set." } },
      ["dictation_id"],
      (input) => (input.saved === undefined || input.saved === null || flag(input, "saved") ? [] : ["--unsave"]),
      (input) => [dictationId(input)],
      APPLIED_WRITES,
    ),
    meetingWrite(
      "sona_dictation_delete",
      "Delete a Sona dictation",
      "Delete a dictation entry and its recording, as the Library's delete does. It cannot be undone.",
      "destroys",
      "dictation-delete",
      { dictation_id: DICTATION_ID },
      ["dictation_id"],
      none,
      (input) => [dictationId(input)],
      APPLIED_WRITES,
    ),
    meetingRead(
      "sona_dictation_receipts",
      "Read how a Sona dictation was made",
      "List the runs one dictation went through, oldest first, as its receipt in the Library shows them: when each ran, the mode and model, the context it drew on, its length and word count, and each delivery attempt. The words themselves are left out; sona_dictations has them. A retry names the run it read again. It needs Settings > Agents > External access, the same grant sona_dictations needs.",
      "dictation-receipts",
      { dictation_id: DICTATION_ID },
      ["dictation_id"],
      none,
      (input) => [dictationId(input)],
    ),
    meetingWrite(
      "sona_meeting_folder_defaults",
      "Set what a Sona meeting folder does",
      "Set a folder's notes template, used for a meeting filed in it when neither the meeting nor its series chose one, and the saved prompts run on each meeting filed in it once its notes are ready. prompts replace the folder's prompts, at most five, in the order given; no_prompts clears them; template none clears the template. Name at least one of template, prompts or no_prompts.",
      "changes",
      "folder-defaults",
      {
        folder: FOLDER,
        template: {
          type: "string",
          enum: ["general", "one-on-one", "interview", "sales-call", "standup", "none"],
          description: "A built-in notes template, or none to clear the folder's.",
        },
        prompts: {
          type: "array",
          items: { type: "string" },
          description: "Saved meeting prompts, by name or id from sona_saved_prompts, in the order they run.",
        },
        no_prompts: { type: "boolean", description: "Run no saved prompts on the folder's meetings." },
      },
      ["folder"],
      (input) => [
        ...assigned("--template", text(input, "template")),
        ...each("--prompt", input, "prompts"),
        ...(flag(input, "no_prompts") ? ["--no-prompts"] : []),
      ],
      (input) => [text(input, "folder", true)],
      APPLIED_WRITES,
    ),
    meetingRead(
      "sona_meeting_templates",
      "List the user's Sona notes templates",
      "List the user's own notes templates: each one's id, name, purpose and sections. sona_series_template's custom takes these ids.",
      "meeting-templates",
      {},
      [],
      none,
      none,
    ),
    meetingWrite(
      "sona_meeting_template_save",
      "Write a Sona notes template",
      "Write one of the user's notes templates, as the template editor does: the template with this name is rewritten, or the one template names when name renames it, and otherwise a new one is made. A name is one line of at most 60 characters; Sona keeps at most 50 templates.",
      "changes",
      "meeting-template-save",
      {
        name: { type: "string", description: "The template's name." },
        sections: {
          type: "array",
          items: { type: "string" },
          description: "The headings the notes are arranged under, in order, one to eight: \"TITLE\", or \"TITLE: what goes under it\".",
        },
        purpose: { type: "string", description: "What the template is for; the notes never show it. Left out, a rewrite keeps its purpose." },
        template: { type: "string", description: "The template to rewrite, by name or id from sona_meeting_templates, when name renames it." },
      },
      ["name", "sections"],
      (input) => [
        ...each("--section", input, "sections"),
        ...assigned("--purpose", text(input, "purpose")),
        ...assigned("--template", text(input, "template")),
      ],
      (input) => [text(input, "name", true)],
      APPLIED_WRITES,
    ),
    meetingWrite(
      "sona_meeting_template_delete",
      "Delete a Sona notes template",
      "Delete one of the user's notes templates. Where it was chosen, the built-in template chosen with it is used. Nothing brings it back.",
      "destroys",
      "meeting-template-delete",
      { template: { type: "string", description: "The template, by name or id from sona_meeting_templates." } },
      ["template"],
      none,
      (input) => [text(input, "template", true)],
      `${GATED_WRITES} Repeating an operation_id answers replayed:true; without one, a repeat once it is gone answers not_found.`,
    ),
    meetingRead(
      "sona_series_automations",
      "List what Sona's meeting series do after a meeting",
      "List the calendar series and what each one does once a meeting's notes are ready: write Reminders, run a Shortcut, send a webhook (shown by its host only) or run a saved prompt, each with whether it is on. These are not sona_automation_list's agent automations. Series kept on this Mac are left out, and series_left_out says when one was. Setting them up stays in the app.",
      "series-automations",
      {},
      [],
      none,
      none,
    ),
    meetingRead(
      "sona_series_automation_runs",
      "Read what ran after a Sona meeting",
      "List what one meeting's series automations did once its notes were ready: each run's kind, state, failure, a one-line detail, how many things it made, and when it started and finished.",
      "series-automation-runs",
      { meeting_id: MEETING_ID },
      ["meeting_id"],
      none,
      meetingOnly,
    ),
    meetingRead(
      "sona_meeting_analytics",
      "Read how a Sona meeting's conversation went",
      "Read how a meeting's conversation went, as its page's analytics show it: each speaker's share of the talking, turns and longest monologue, how often the speakers switched, and how many times each keyword tracker was heard, with the lines. Reading it may work the numbers out first, as opening the page does.",
      "meeting-analytics",
      { meeting_id: MEETING_ID },
      ["meeting_id"],
      none,
      meetingOnly,
    ),
    meetingRead(
      "sona_meeting_people",
      "Read what came before a Sona meeting with each person",
      "List the people in a meeting and what came before it with each, as its page's people show them: how many meetings came before, the last one, and the top open item. Meetings kept on this Mac are left out of the count, the last one and the open item.",
      "meeting-people",
      { meeting_id: MEETING_ID },
      ["meeting_id"],
      none,
      meetingOnly,
    ),
    meetingRead(
      "sona_meeting_questions",
      "Read the questions asked of a Sona meeting",
      "List the questions asked of a meeting, each with its id, answer, state and the lines it cites. A question that reads a meeting kept on this Mac is left out, and left_out says so.",
      "meeting-questions",
      { meeting_id: MEETING_ID },
      ["meeting_id"],
      none,
      meetingOnly,
    ),
    meetingWrite(
      "sona_meeting_question_forget",
      "Forget a question asked of a Sona meeting",
      "Forget a question asked of a meeting, and its answer. Nothing brings it back.",
      "destroys",
      "meeting-question-forget",
      {
        meeting_id: MEETING_ID,
        question_id: { type: "string", description: "The question's id from sona_meeting_questions." },
      },
      ["meeting_id", "question_id"],
      none,
      (input) => [text(input, "meeting_id", true), text(input, "question_id", true)],
    ),
    meetingRead(
      "sona_meeting_links",
      "List the links kept from a Sona meeting",
      "List the links kept from the windows that were in front while a meeting recorded, as its page shows them, each with its id.",
      "meeting-links",
      { meeting_id: MEETING_ID },
      ["meeting_id"],
      none,
      meetingOnly,
    ),
    meetingWrite(
      "sona_meeting_link_remove",
      "Remove a link from a Sona meeting",
      "Remove one of a meeting's links. Nothing brings it back.",
      "destroys",
      "meeting-link-remove",
      {
        meeting_id: MEETING_ID,
        link_id: { type: "string", description: "The link's id from sona_meeting_links." },
      },
      ["meeting_id", "link_id"],
      none,
      (input) => [text(input, "meeting_id", true), text(input, "link_id", true)],
    ),
    meetingWrite(
      "sona_meeting_context",
      "Say what kind of Sona meeting it was, or where",
      "Set what kind of conversation a meeting was, where it happened, or both, as the kind and place on its page do. A place needs its name, lat and lon; no_place takes the place off. Name at least one of kind, place or no_place.",
      "changes",
      "meeting-context",
      {
        meeting_id: MEETING_ID,
        kind: {
          type: "string",
          enum: ["unspecified", "huddle", "online-call", "in-person", "note-session", "imported"],
          description: "What kind of conversation it was; unspecified is a plain conversation.",
        },
        place: { type: "string", description: "Where it happened, by name. Give lat and lon with it." },
        lat: { type: "number", minimum: -90, maximum: 90, description: "The place's latitude in degrees." },
        lon: { type: "number", minimum: -180, maximum: 180, description: "The place's longitude in degrees." },
        no_place: { type: "boolean", description: "Take the place off the meeting." },
      },
      ["meeting_id"],
      (input) => [
        ...assigned("--kind", text(input, "kind")),
        ...assigned("--place", text(input, "place")),
        ...degrees("--lat", input, "lat"),
        ...degrees("--lon", input, "lon"),
        ...(flag(input, "no_place") ? ["--no-place"] : []),
      ],
      meetingOnly,
    ),
    meetingRead(
      "sona_context_suggestions",
      "Read what a Sona recording may be",
      "List the maybes waiting on one recording: the event, person, project, kind, place or earlier plan it may be, each with the id sona_filing takes. Maybes drawn on a meeting kept on this Mac are left out, and so is a place only such a meeting saved. Reading them may work out new ones first, as opening the recording does.",
      "context-suggestions",
      { meeting_id: MEETING_ID },
      ["meeting_id"],
      none,
      meetingOnly,
    ),
    meetingRead(
      "sona_untracked_actions",
      "List meeting commitments no Sona task tracks",
      "List commitments from finished meetings that no task tracks yet and nobody set aside, by meeting: each one's loop_id for sona_planning_track_action, what it says, who owes it, the words it came from and when. meeting_id narrows it to one meeting. Meetings kept on this Mac are left out.",
      "untracked",
      { meeting_id: MEETING_ID },
      [],
      none,
      (input) => {
        const meeting = text(input, "meeting_id");
        return meeting === null ? [] : [meeting];
      },
    ),
    meetingWrite(
      "sona_call_name_dismiss",
      "Turn down a name a call offered in Sona",
      "Turn down the name a call offered for one of a meeting's speakers, so the meeting's page stops offering it. When the call offers no name for that speaker, it answers replayed:true.",
      "changes",
      "call-name-dismiss",
      { meeting_id: MEETING_ID, speaker: SPEAKER },
      ["meeting_id", "speaker"],
      none,
      (input) => [text(input, "meeting_id", true), text(input, "speaker", true)],
    ),
    meetingWrite(
      "sona_document_marked_copy",
      "Save a marked copy of a PDF in a Sona meeting",
      "Save a copy of a PDF added to a meeting with each passage that differs from what was said marked, and a note beside it saying who said what, when, in which meeting, as the document's marked copy in the app does. Only a PDF with differences in sona_documents can be marked; a difference with no page is left unmarked.",
      "changes",
      "doc-marked-copy",
      {
        document_id: { type: "string", description: "The PDF's id from sona_documents with meeting_id." },
        meeting_id: MEETING_ID,
        out: { ...OUT, description: "Absolute path of the .pdf to write; Sona replaces it whole." },
      },
      ["document_id", "meeting_id", "out"],
      (input) => [`--meeting=${text(input, "meeting_id", true)}`, `--out=${text(input, "out", true)}`],
      (input) => [text(input, "document_id", true)],
      `A meeting kept on this Mac answers not_found. ${GATED_WRITES} Each call saves the file again.`,
    ),
  ];
}

function people(input: ToolInput): string {
  const parsed = z.array(z.string()).safeParse(input.people);
  if (!parsed.success) throw new SonaInputError("people must be a list of strings.");
  return parsed.data.map((name) => name.trim()).filter((name) => name !== "").join(",");
}

export const TOOLS: readonly ToolDefinition[] = [
  {
    name: "sona_search",
    title: "Search Sona",
    description:
      "Search retained meetings, dictations, people, loops, notes and tasks in one call. Results include matching text and a sona:// link; a task row is titled with its handle (S-12) for sona_work_get, and matches its title, details or comments. Meetings kept on this Mac, and tasks drawn from them, are left out. Read reason before treating an empty result as complete; semantic_unavailable means only literal matches were available. Notes and tasks are local data exposed through Sona's external-access grant, not remote panel context.",
    inputSchema: {
      type: "object",
      properties: {
        query: {
          type: "string",
          description:
            "What to look for. Words are ANDed: every one has to appear.",
        },
        scope: {
          type: "string",
          enum: [...SCOPES],
          description:
            "Which records to search. 'all' includes notes and tasks; selecting one scope skips other sources.",
        },
        limit: LIMIT,
      },
      required: ["query"],
      additionalProperties: false,
    },
    argv: (input) => [
      "--query",
      text(input, "query", true),
      ...optional("--scope", text(input, "scope")),
      ...optional("--limit", count(input, "limit")),
    ],
  },
  {
    name: "sona_help",
    title: "Search Sona's help",
    description:
      "Answer 'how do I…' questions about Sona from the guide and the keyboard shortcuts it ships with. Returns sections, best match first, each with source ('guide' or 'shortcuts'), title and text; shortcut lines read 'New task: c'. Reads no recordings or settings, so it needs no External access.",
    inputSchema: {
      type: "object",
      properties: {
        query: {
          type: "string",
          description: "The question or words, such as 'new task' or 'export meetings'.",
        },
        limit: {
          type: "integer",
          minimum: 1,
          maximum: 20,
          description: "How many sections to return. Sona defaults to 5.",
        },
      },
      required: ["query"],
      additionalProperties: false,
    },
    argv: (input) => [
      `--help-search=${text(input, "query", true)}`,
      "--json",
      ...optional("--limit", count(input, "limit")),
    ],
  },
  {
    name: "sona_meetings",
    title: "List Sona meetings",
    description:
      "List retained meetings, newest first, with each one's status, recorded length, speakers and one-line headline.",
    inputSchema: {
      type: "object",
      properties: {
        last: {
          type: "integer",
          minimum: 1,
          maximum: 100,
          description:
            "How many of the most recent meetings to return. Cannot be combined with from/to.",
        },
        from: {
          type: "string",
          description:
            "Earliest local day to include, as YYYY-MM-DD. Requires 'to'.",
        },
        to: {
          type: "string",
          description:
            "Latest local day to include, as YYYY-MM-DD. The whole day is included. Requires 'from'.",
        },
      },
      additionalProperties: false,
    },
    argv: (input) => [
      "--meetings",
      ...optional("--last", count(input, "last")),
      ...optional("--from", text(input, "from")),
      ...optional("--to", text(input, "to")),
    ],
  },
  {
    name: "sona_meeting",
    title: "Read a Sona meeting",
    description:
      "Read one meeting: its generated summary, the ledger headline, the notes typed during it, and every loop and commitment it left, each with who owes it and whether it is done.",
    inputSchema: {
      type: "object",
      properties: { meeting_id: MEETING_ID },
      required: ["meeting_id"],
      additionalProperties: false,
    },
    argv: (input) => ["--meeting", text(input, "meeting_id", true)],
  },
  {
    name: "sona_transcript",
    title: "Read a Sona transcript",
    description:
      "Read one meeting's retained transcript with speaker labels and offsets. text stays the effective corrected reading; raw_text preserves captured words, corrected_text is the separate human edit or null. Segment, transcript revision and edit revision identify the evidence. Removed lines remain excluded.",
    inputSchema: {
      type: "object",
      properties: { meeting_id: MEETING_ID },
      required: ["meeting_id"],
      additionalProperties: false,
    },
    argv: (input) => ["--transcript", text(input, "meeting_id", true)],
  },
  {
    name: "sona_action_items",
    title: "List Sona action items",
    description:
      "List loops and commitments across every meeting. Pass next_cursor from an earlier result as after, with the same filters, to continue after that loop. `reason` says why a page is empty: `awaiting_continuity` when a meeting's continuity pass has not run and its rows are not reportable yet, `filtered_out` when the status or side filter excluded every row, `no_rows` when the corpus holds none.",
    inputSchema: {
      type: "object",
      properties: {
        status: {
          type: "string",
          enum: [...STATUSES],
          description:
            "Keep only rows in this state. Omit to get every state, including dropped and carried-forward rows.",
        },
        side: {
          type: "string",
          enum: [...SIDES],
          description:
            "Keep only rows on one side of the conversation: 'mine' is what the user owes, 'waiting' is what somebody else owes them.",
        },
        after: {
          type: "string",
          description:
            "The next_cursor from an earlier result. Keep the same status and side filters when resuming.",
        },
        limit: LIMIT,
      },
      additionalProperties: false,
    },
    argv: (input) => {
      const side = text(input, "side");
      return [
        "--loops",
        ...optional("--status", text(input, "status")),
        ...(side === null ? [] : [side === "mine" ? "--mine" : "--waiting"]),
        ...optional("--after", text(input, "after")),
        ...optional("--limit", count(input, "limit")),
      ];
    },
  },
  {
    name: "sona_people",
    title: "Find people in Sona",
    description:
      "Look somebody up by name, alias or calendar address, and get back their profile: how many meetings they were in, when the last one was, and what it left. `reason` says why a lookup found nobody: `people_index_empty` when diarization has not named anybody yet, so no name can match, or `no_rows` when people are indexed and this name is not one of them.",
    inputSchema: {
      type: "object",
      properties: {
        name: {
          type: "string",
          description:
            "A name, alias or calendar address. Words are ANDed: every one has to appear in the names the person answers to.",
        },
        limit: LIMIT,
      },
      required: ["name"],
      additionalProperties: false,
    },
    argv: (input) => [
      "--people",
      text(input, "name", true),
      ...optional("--limit", count(input, "limit")),
    ],
  },
  {
    name: "sona_person_catch_up",
    title: "Catch up before talking",
    description:
      "Read a person's sourced catch-up, attributed words, linked notes, explicit assignments and evidence differences from Sona's shared person-memory snapshot. catch_up contains ids into the snapshot, not generated answers. Quotes, corrections and AI ledger interpretation stay distinct. Read limitations and cite source links; no identity or commitment is inferred from a matching name.",
    inputSchema: {
      type: "object",
      properties: {
        person_id: PERSON_ID,
        since_utc_ms: SINCE_UTC_MS,
      },
      required: ["person_id"],
      additionalProperties: false,
    },
    argv: (input) => [
      "--person-catch-up",
      text(input, "person_id", true),
      ...optional("--since-utc-ms", count(input, "since_utc_ms")),
    ],
  },
  {
    name: "sona_person_changes",
    title: "Read what changed",
    description:
      "Compare a person's retained source evidence since a UTC boundary. Each snapshot.changes entry includes earlier and later text, separate source links and interpretation labels. A text difference is not proof a decision changed or that two statements contradict. No comparable evidence means unknown, not no change. Uses the same snapshot as the native person page and catch-up.",
    inputSchema: {
      type: "object",
      properties: {
        person_id: PERSON_ID,
        since_utc_ms: SINCE_UTC_MS,
      },
      required: ["person_id", "since_utc_ms"],
      additionalProperties: false,
    },
    argv: (input) => {
      const since = count(input, "since_utc_ms");
      if (since === null) throw new SonaInputError("since_utc_ms is required.");
      return [
        "--person-changes",
        text(input, "person_id", true),
        "--since-utc-ms",
        since,
      ];
    },
  },
  {
    name: "sona_person_stats",
    title: "Read a person's numbers",
    description:
      "Read the numbers a person's page in Sona leads with: confirmed and suggested meeting counts, time recorded together, when you last met, their average talk share in permille, ledger outcomes (landed, open, dropped), open loops you owe and owed to you and how many of them came up in more than one meeting of a series (carried_over), plans heard naming this person whose time passed with no recording of them (plans_without_record; sona_plans lists them), confirmed meetings in each of the last 52 local weeks (oldest first, weeks start Monday, null before the corpus's first meeting) and the usual gap in days between meeting days. Suggested links count only as suggested. Unavailable numbers are null, not zero. No transcript text, titles or names. Requires external access; no writes.",
    inputSchema: {
      type: "object",
      properties: { person_id: PERSON_ID },
      required: ["person_id"],
      additionalProperties: false,
    },
    argv: (input) => ["--person-stats", text(input, "person_id", true)],
  },
  {
    name: "sona_upcoming",
    title: "List upcoming meetings",
    description:
      "List today and the next seven days of calendar: each event's title, times, attendees, join link, and — for a recurring one — its series key and whether it records itself. Returns calendar_access_subject set to responsible_process and calendar_access. On macOS the latter is the TCC result for the headless caller's responsible process, often the terminal, not a claim about the installed GUI. An empty list under anything but 'authorized' means this request cannot read the calendar, not that the GUI lacks a grant.",
    inputSchema: {
      type: "object",
      properties: { limit: LIMIT },
      additionalProperties: false,
    },
    argv: (input) => [
      "--upcoming",
      ...optional("--limit", count(input, "limit")),
    ],
  },
  {
    name: "sona_plans",
    title: "List plans heard in meetings",
    description:
      "List the plans to meet that were said aloud in recorded meetings, newest first: what, the time as said and the time Sona read it as (null when the words named none; all_day when they named a day only), the people and place as said, the exact quote, and status — heard, on_calendar, happened (a later recording overlapped it with one of its people) or no_record (its time passed with no such recording). Plans from a series kept on this Mac are left out. Requires external access; no writes, and nothing is added to any calendar.",
    inputSchema: {
      type: "object",
      properties: { limit: LIMIT },
      additionalProperties: false,
    },
    argv: (input) => ["--plans", ...optional("--limit", count(input, "limit"))],
  },
  {
    name: "sona_bookmarks",
    title: "List bookmarks pressed while recording",
    description:
      "List the bookmarks pressed during recordings, newest meeting first: each one's kind (mark, decision, question or todo), its label if one was typed, how far into the recording it was pressed, and a sona://meeting link that opens at that moment. Meetings from a series kept on this Mac are left out. Requires external access; no writes.",
    inputSchema: {
      type: "object",
      properties: { limit: LIMIT },
      additionalProperties: false,
    },
    argv: (input) => [
      "--bookmarks",
      ...optional("--limit", count(input, "limit")),
    ],
  },
  {
    name: "sona_roster",
    title: "Read the names a call listed",
    description:
      "Read the names of the other people a meeting's call app listed while it was recorded, as the call showed them, and which app they came from (null when names were not read). Names are never linked to people here. A meeting from a series kept on this Mac is refused as not found. Requires external access; no writes.",
    inputSchema: {
      type: "object",
      properties: { meeting_id: MEETING_ID },
      required: ["meeting_id"],
      additionalProperties: false,
    },
    argv: (input) => ["--roster", text(input, "meeting_id", true)],
  },
  {
    name: "sona_place",
    title: "Read where a meeting was recorded",
    description:
      "Read the place set for a meeting (name, latitude, longitude; null when none was set) and the other recordings within 100 m of it, newest first. A meeting from a series kept on this Mac is refused as not found and never listed nearby. Requires external access; no writes and no map lookups.",
    inputSchema: {
      type: "object",
      properties: { meeting_id: MEETING_ID, limit: LIMIT },
      required: ["meeting_id"],
      additionalProperties: false,
    },
    argv: (input) => [
      "--place",
      text(input, "meeting_id", true),
      ...optional("--limit", count(input, "limit")),
    ],
  },
  {
    name: "sona_projects",
    title: "List Sona personal projects",
    description:
      "List saved local personal projects, most recently updated first, with their saved titles, states, revisions, task counts and next saved task or milestone due date. Returns at most 100 rows. Read has_more and complete before claiming the list is complete. Requires Sona's existing external-access grant; no project is changed.",
    inputSchema: {
      type: "object",
      properties: { limit: LIMIT },
      additionalProperties: false,
    },
    argv: (input) => ["--projects", ...optional("--limit", count(input, "limit"))],
  },
  {
    name: "sona_project_get",
    title: "Read a Sona personal project",
    description:
      "Read one saved personal project with its description, its pulse (done, open and overdue task counts, next due date, meetings in the last 7 days, and person ids owning open work), milestones, tasks, states, revisions and exact source references. Owner and source availability are resolved live by the native planner. Unavailable sources have available:false, no title and no link. Nullable due dates are saved values, not inferred deadlines. Owners are explicit personal-plan assignments, not team membership. Requires external access; no writes, notifications or provider calls.",
    inputSchema: {
      type: "object",
      properties: { project_id: PROJECT_ID },
      required: ["project_id"],
      additionalProperties: false,
    },
    argv: (input) => ["--project", text(input, "project_id", true)],
  },
  {
    name: "sona_notes",
    title: "List Sona notes",
    description:
      "List retained notes, most recently updated first. Read one with sona_note for its body and source links. No note is changed.",
    inputSchema: {
      type: "object",
      properties: { limit: LIMIT },
      additionalProperties: false,
    },
    argv: (input) => ["--notes", ...optional("--limit", count(input, "limit"))],
  },
  {
    name: "sona_note",
    title: "Read a Sona note",
    description:
      "Read one note with linked source records, saved passage references, interpretation label, related notes and connection reasons. interpretation:true means the note is AI interpretation, not a direct transcript quote. Deleted or unavailable sources have available:false and disclose no source title, content or link.",
    inputSchema: {
      type: "object",
      properties: {
        note_id: {
          type: "string",
          description:
            "The note uuid from sona_notes, sona_search or a sona://note/<id> link.",
        },
      },
      required: ["note_id"],
      additionalProperties: false,
    },
    argv: (input) => ["--note", text(input, "note_id", true)],
  },
  {
    name: "sona_note_context",
    title: "Read relevant note context",
    description:
      "Find matching retained notes with matched_text, current note bodies, resolved sources, passage references, interpretation labels and connection reasons. Uses the requested local note-search page limit; related-note bodies outside the page are not exported. interpretation:true is not a direct quote. Read has_more and reason. Unavailable sources expose no previous content. No provider is called and no note is changed.",
    inputSchema: {
      type: "object",
      properties: {
        query: {
          type: "string",
          description: "Words remembered from a note. Every word must match.",
        },
        limit: LIMIT,
      },
      required: ["query"],
      additionalProperties: false,
    },
    argv: (input) => [
      "--note-context",
      text(input, "query", true),
      ...optional("--limit", count(input, "limit")),
    ],
  },
  {
    name: "sona_note_versions",
    title: "List saved note versions",
    description:
      "List a note's retained saved versions, newest first, with version ids, save times, kinds and sizes. Autosaves may merge within ten minutes; at most 50 versions are retained. Use these ids with sona_note_diff.",
    inputSchema: {
      type: "object",
      properties: {
        note_id: { type: "string", description: "The note uuid." },
      },
      required: ["note_id"],
      additionalProperties: false,
    },
    argv: (input) => ["--note-versions", text(input, "note_id", true)],
  },
  {
    name: "sona_note_diff",
    title: "Compare saved note versions",
    description:
      "Read the exact line replacement between two retained versions without changing the note. from_source and to_source identify both saved versions with source links, times and kinds. Line text preserves original line endings. This is one replacement hunk, not a minimal edit script. Omit to_version to compare with the newest saved version.",
    inputSchema: {
      type: "object",
      properties: {
        note_id: { type: "string", description: "The note uuid." },
        from_version: {
          type: "integer",
          minimum: 1,
          description: "A saved version id from sona_note_versions.",
        },
        to_version: {
          type: "integer",
          minimum: 1,
          description:
            "The destination saved version id; defaults to newest saved version.",
        },
      },
      required: ["note_id", "from_version"],
      additionalProperties: false,
    },
    argv: (input) => {
      const from = count(input, "from_version");
      if (from === null) throw new SonaInputError("from_version is required.");
      return [
        "--note-diff",
        text(input, "note_id", true),
        "--from-version",
        from,
        ...optional("--to-version", count(input, "to_version")),
      ];
    },
  },
  {
    name: "sona_stats",
    title: "Read Sona corpus statistics",
    description:
      "Read content-free statistics for all retained meetings, dictations and notes, with measured time, population, counting methods and up to 25 sample source links per dataset. Sample links do not enumerate every counted record. Each dataset or source sample can be unavailable with an error; complete:false means partial coverage. Never treat unavailable as zero. Meeting duration counts verified audio intervals once even when capture sources overlap.",
    inputSchema: {
      type: "object",
      properties: {},
      additionalProperties: false,
    },
    argv: () => ["--stats"],
  },
  {
    name: "sona_events",
    title: "Read Sona events",
    description:
      "Read receipts and workflow results, newest first. Pass next_cursor as after to continue. This read does not change the corpus.",
    inputSchema: {
      type: "object",
      properties: {
        after: {
          type: "string",
          description: "An event next_cursor from the previous page.",
        },
        limit: LIMIT,
      },
      additionalProperties: false,
    },
    argv: (input) => [
      "--events",
      ...optional("--after", text(input, "after")),
      ...optional("--limit", count(input, "limit")),
    ],
  },
  {
    name: "sona_loop_resolve",
    title: "Resolve a Sona loop",
    description:
      "Mark one loop or commitment done, and get back the operation receipt. It reads the loop revision before writing, so it requires both Settings > Agents > External access and External mutations. If either is off, Sona returns consent_required and names the missing setting. The receipt's result is 'committed' when the write landed and 'rejected' when the meeting moved underneath it.",
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        loop_id: {
          type: "string",
          description:
            "The loop's own address, as it appears in a sona://loop/<id> link or in the id field of a sona_action_items row.",
        },
      },
      required: ["loop_id"],
      additionalProperties: false,
    },
    argv: (input) => ["--loop-resolve", text(input, "loop_id", true)],
  },
  {
    name: "sona_work_list",
    title: "List Sona tasks",
    description:
      "List tasks in Sona's tracker, most urgent first: priority, then due day; order_by sorts by due, updated, created or manual instead. Without status it lists triage and open work that is neither archived nor snoozed. ready:true lists only Todo tasks that nothing open blocks and that are not snoozed, the work to pick up next, and takes only the side, owner, project, label, priority, due_by, due, meeting_id, search, cycle, limit, order_by, cursor and fields filters. Each task has a handle (S-12) that works wherever a task is asked for, its id, status, priority, owner, due_date, follow_up_at_ms for work someone else owes, focus when it is one of today's focus picks, project, labels, cycle, parent, revision and, for work raised in a meeting, the quote and a sona://loop link. at_risk marks the user's work due within two days with no free hour left on its due day; repeat says how a repeating task comes back and how many of its instances were done in time. Work from meetings kept on this Mac is left out. Read total and has_more before treating the list as complete; when has_more is true, pass next_cursor as cursor, with the same filters, for the next page.",
    inputSchema: {
      type: "object",
      properties: {
        ready: {
          type: "boolean",
          description:
            "List only the Todo tasks that are ready to start: unblocked and not snoozed.",
        },
        status: {
          type: "string",
          description:
            "Comma-separated: triage, backlog, todo, in_progress, done, canceled, duplicate, open, closed or all.",
        },
        side: WORK_SIDE,
        owner: {
          type: "string",
          description:
            "People by name or id, comma-separated. me or nobody work too, on their own and without side.",
        },
        project: {
          type: "string",
          description:
            "Projects by name or id, comma-separated; none for work in no project.",
        },
        label: {
          type: "string",
          description: "Labels by name or id, comma-separated: work with any of them.",
        },
        priority: {
          type: "string",
          description: "Comma-separated: urgent, high, medium, low or none.",
        },
        due_by: {
          type: "string",
          description: "Due on or before this local day: YYYY-MM-DD, today or tomorrow.",
        },
        due: DUE_WINDOWS,
        meeting_id: {
          ...MEETING_ID,
          description: "Only work raised in this meeting. " + MEETING_ID.description,
        },
        search: {
          type: "string",
          description: "Words in the title or details, or a task handle such as S-12.",
        },
        cycle: {
          type: "string",
          description: "Only work planned in this cycle: current, next, its number, or none.",
        },
        parent: {
          type: "string",
          description:
            "Only the sub-tasks of this task, by handle (S-12) or id; none for work under no other task. Not with ready.",
        },
        cycle_scope: {
          type: "string",
          enum: ["planned", "added"],
          description:
            "Only work in a cycle that was planned when the cycle began (rolled-over work counts), or only work added after it began. Not with ready.",
        },
        for: {
          type: "string",
          description:
            "Only work for these people, the ones it is owed to: names or ids, comma-separated. Not with ready.",
        },
        completed: {
          type: "string",
          description:
            "Only work marked done in this window: YYYY-MM-DD, today, yesterday, this_week, last_week, this_month or last_month. Not with ready.",
        },
        view: {
          type: "string",
          description:
            "Start from a saved view's filters, by name or id; the other filters narrow it.",
        },
        archived: { type: "boolean", description: "Include archived work." },
        snoozed: { type: "boolean", description: "Include snoozed work." },
        source: {
          type: "string",
          description:
            "Only work that came from these, comma-separated: meeting, dictation, agent, person. Not with ready.",
        },
        stale: {
          type: "boolean",
          description: "Only open work nobody has touched for 30 days. Not with ready.",
        },
        delegate: {
          type: "string",
          description:
            "Only work delegated to this agent, by the name it gave; any for every delegated task, none for work no agent has. Not with ready.",
        },
        repeating: {
          type: "boolean",
          description: "True keeps only tasks with a repeat rule. False leaves the list unchanged. Not with ready.",
        },
        filter: FILTER,
        where: {
          type: "string",
          description:
            'The filter in plain words, such as "high priority bugs due this week that are mine". The answer\'s read_as gives each condition the words were read as (the same shape filter takes) and not_understood the words that did not narrow the list; check it before trusting the list. Not with ready.',
        },
        sum: {
          type: "string",
          enum: ["estimate"],
          description: "Return estimate_total across all matching tasks, before pagination. Not with ready.",
        },
        limit: LIMIT,
        order_by: {
          type: "string",
          enum: ["priority", "due", "updated", "created", "status", "manual"],
          description:
            "priority (the default: priority, then the soonest due), due (soonest first), updated or created (newest first), status (work under way first), or manual (the order the user arranged tasks in; sona_work_move changes it).",
        },
        cursor: {
          type: "string",
          description:
            "The next_cursor of the page before, to read the tasks after it. Keep the filters the same; the cursor keeps its order.",
        },
        fields: {
          type: "string",
          description:
            "Only these fields of each task, comma-separated, such as title,status,due_date; id and handle always come. Field names are the keys a task has in the answer.",
        },
        order_dir: {
          type: "string",
          enum: ["asc", "desc"],
          description:
            "Which way order_by runs: priority desc is urgent first, due asc soonest first, updated and created desc newest first. Each order runs its own way unless given.",
        },
        no_priority_first: {
          type: "boolean",
          description: "Ordered by priority, put work with no priority first instead of last.",
        },
        group_by: {
          type: "string",
          enum: ["status", "owner", "project", "meeting", "due", "priority", "cycle", "label", "milestone", "none"],
          description:
            "Group the page's tasks as the app's list does; groups lists each group's key (status:done), title, count and task handles. With view, the view's grouping unless given. Not with ready.",
        },
        sub_group_by: {
          type: "string",
          enum: ["status", "owner", "project", "meeting", "due", "priority", "cycle", "label", "milestone", "none"],
          description: "Split each group again by a second grouping, in each group's groups. Not with ready.",
        },
        nested: {
          type: "boolean",
          description:
            "Put each sub-task in its parent's children when both are on the page, at any depth, instead of listing it on its own. Not with ready.",
        },
        facets: {
          type: "string",
          description:
            "Count the matching tasks, before limit, by each value of these fields, comma-separated: status, priority, owner, project, label, cycle, milestone, estimate, delegate. facets gives each value as filter takes it, its name and its count, most first. Not with ready.",
        },
      },
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      flag(input, "ready") ? "ready" : "list",
      ...scopeFlags(input),
      ...assigned("--status", text(input, "status")),
      ...assigned("--view", text(input, "view")),
      ...(flag(input, "archived") ? ["--archived"] : []),
      ...(flag(input, "snoozed") ? ["--snoozed"] : []),
      ...(flag(input, "ready") ? [] : assigned("--source", text(input, "source"))),
      ...(flag(input, "ready") || !flag(input, "stale") ? [] : ["--stale"]),
      ...(flag(input, "ready") ? [] : assigned("--delegate", text(input, "delegate"))),
      ...(flag(input, "repeating") ? ["--repeating"] : []),
      ...(flag(input, "ready") ? [] : assigned("--parent", text(input, "parent"))),
      ...(flag(input, "ready") ? [] : assigned("--cycle-scope", text(input, "cycle_scope"))),
      ...(flag(input, "ready") ? [] : assigned("--for", text(input, "for"))),
      ...(flag(input, "ready") ? [] : assigned("--completed", text(input, "completed"))),
      ...conditions(input),
      ...(flag(input, "ready") ? [] : assigned("--where", text(input, "where"))),
      ...assigned("--limit", count(input, "limit")),
      ...assigned("--order-by", text(input, "order_by")),
      ...assigned("--order-dir", text(input, "order_dir")),
      ...(flag(input, "no_priority_first") ? ["--no-priority-first"] : []),
      ...(flag(input, "ready") ? [] : assigned("--group-by", text(input, "group_by"))),
      ...(flag(input, "ready") ? [] : assigned("--sub-group-by", text(input, "sub_group_by"))),
      ...(flag(input, "ready") || !flag(input, "nested") ? [] : ["--tree"]),
      ...(flag(input, "ready") ? [] : assigned("--facets", text(input, "facets"))),
      ...(flag(input, "ready") ? [] : assigned("--sum", text(input, "sum"))),
      ...assigned("--cursor", text(input, "cursor")),
      ...assigned("--fields", text(input, "fields")),
      "--json",
    ],
  },
  {
    name: "sona_work_get",
    title: "Read a Sona task",
    description:
      "Read one task: every field and a sona://task link (link) that opens it in Sona, how often it repeats, the meeting quote it came from with its speaker and a sona://loop link, the tasks it blocks, is blocked by or relates to (a blocker that is done or canceled reads as related, as Sona shows it), the task it sits under (parent) and its sub-tasks with how many are done (sub_tasks), its reminder, the agent sessions working on it (sessions), its comment threads with replies, its attachments (files with the path of Sona's copy, and links), its evidence (meetings, notes, dictation quotes and links), what Sona suggests for it while it waits in triage (owner, due day, project, duplicate) with the reason and quote, and its history, each entry marked as made by the user (me), Sona or an agent, an agent's with how it came (via: mcp, cli, or chat for a change the user approved in Talk to Sona), and the created entry of a task heard in a meeting naming that meeting. Writing S-12 in a description or comment links that task as related.",
    inputSchema: {
      type: "object",
      properties: { task: TASK },
      required: ["task"],
      additionalProperties: false,
    },
    argv: (input) => ["work", "show", "--json", "--", text(input, "task", true)],
  },
  {
    name: "sona_work_follow_up",
    title: "Draft a meeting's follow-up",
    description:
      "Read who owes what from one meeting, by when, with the words each promise was said in: the open and triage tasks the meeting raised, grouped by owner, and the follow-up message ready to send. Sona sends nothing.",
    inputSchema: {
      type: "object",
      properties: {
        meeting: { type: "string", description: "The meeting's id." },
      },
      required: ["meeting"],
      additionalProperties: false,
    },
    argv: (input) => ["work", "follow-up", "--json", "--", text(input, "meeting", true)],
  },
  {
    name: "sona_work_export",
    title: "Export Sona tasks as Markdown or CSV",
    description:
      "Write the tasks that match the filters to this Mac: with directory, into a folder as Markdown, one S-12.md file per task with its fields, details and meeting quote, replacing files of the same name, the folder made when missing; with path, as one CSV file a spreadsheet opens, a row per task in the order the list shows them (ID, title, status, priority, owner, project, labels, due, cycle, estimate, parent, created, updated, completed, link), replacing that file. Name exactly one. Without status it writes triage and open work; view starts from a saved view's filters and order. Returns the format, the files written and the task count. It needs Settings > Agents > External access and External mutations; with either off Sona refuses with consent_required and names the setting.",
    mutates: "changes",
    optIn: true,
    idempotent: true,
    inputSchema: {
      type: "object",
      properties: {
        directory: {
          type: "string",
          description: "The folder to write Markdown files into, as an absolute path.",
        },
        path: {
          type: "string",
          description:
            "The CSV file to write, as an absolute path ending in .csv. Sona replaces only a .csv file there, never a link or another kind of file.",
        },
        view: {
          type: "string",
          description: "Start from a saved view's filters and order, by name or id; the other filters narrow it.",
        },
        status: {
          type: "string",
          description:
            "Comma-separated: triage, backlog, todo, in_progress, done, canceled, duplicate, open, closed or all.",
        },
        side: WORK_SIDE,
        owner: { type: "string", description: "People by name or id, comma-separated; me or nobody." },
        project: { type: "string", description: "Projects by name or id, comma-separated; none for work in no project." },
        label: { type: "string", description: "Labels by name or id, comma-separated: work with any of them." },
        priority: { type: "string", description: "Comma-separated: urgent, high, medium, low or none." },
        due_by: { type: "string", description: "Due on or before this local day: YYYY-MM-DD, today or tomorrow." },
        due: DUE_WINDOWS,
        meeting_id: {
          ...MEETING_ID,
          description: "Only work raised in this meeting. " + MEETING_ID.description,
        },
        search: { type: "string", description: "Words in the title, details or comments, or a task handle such as S-12." },
        cycle: { type: "string", description: "Only work planned in this cycle: current, next, its number, or none." },
        parent: { type: "string", description: "Only the sub-tasks of this task, by handle or id; none for work under no other task." },
        archived: { type: "boolean", description: "Include archived work." },
        snoozed: { type: "boolean", description: "Include snoozed work." },
        filter: FILTER,
      },
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "export",
      ...exportTarget(input),
      ...assigned("--view", text(input, "view")),
      ...scopeFlags(input),
      ...assigned("--status", text(input, "status")),
      ...assigned("--parent", text(input, "parent")),
      ...(flag(input, "archived") ? ["--archived"] : []),
      ...(flag(input, "snoozed") ? ["--snoozed"] : []),
      ...conditions(input),
      "--json",
    ],
  },
  {
    name: "sona_work_counts",
    title: "Read my work in Sona",
    description:
      "Read the tracker's counts (triage waiting, your open work, overdue, due today, waiting on others and how many of those are due a follow-up), then the open tasks the user owes and the open tasks others owe the user, most urgent first.",
    inputSchema: {
      type: "object",
      properties: {
        limit: {
          ...LIMIT,
          description: "How many tasks to return per list. Sona defaults to 25 and caps at 100.",
        },
      },
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "mine",
      ...assigned("--limit", count(input, "limit")),
      "--json",
    ],
  },
  {
    name: "sona_work_create",
    title: "Create a Sona task",
    description: `Create a task: Todo, no priority and no owner unless told otherwise. ${WRITES} Calling again with the same arguments on the same day returns the first task with replayed:true instead of a second one; pass a new operation_id to create a twin on purpose.`,
    mutates: "changes",
    idempotent: true,
    inputSchema: {
      type: "object",
      properties: {
        title: { type: "string", description: "The task's title." },
        ...FIELDS,
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["title"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "create",
      ...fieldFlags(input),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "title", true),
    ],
  },
  {
    name: "sona_work_update",
    title: "Change Sona tasks",
    description: `Change one task or several. Several tasks take the same change together or not at all; add_labels and remove_labels go task by task. Fields left out stay as they are, and tasks already as asked are reported under skipped. dry_run:true returns each field's from and to, and whether a meeting commitment would close or reopen, without writing. ${WRITES}`,
    mutates: "changes",
    idempotent: true,
    inputSchema: {
      type: "object",
      properties: {
        tasks: TASKS,
        title: { type: "string", description: "A new title." },
        ...FIELDS,
        add_labels: {
          type: "string",
          description: "Labels to add, by name or id, comma-separated.",
        },
        remove_labels: {
          type: "string",
          description: "Labels to remove, by name or id, comma-separated.",
        },
        parent: {
          type: "string",
          description:
            "Put the tasks under another task (handle, number or id); null or none lifts them back to top level. A task cannot go under itself or one of its own sub-tasks.",
        },
        snooze_until: {
          type: "string",
          description:
            "Hide the task until this local day: YYYY-MM-DD, today, tomorrow, later-today (the next hour three hours from now, refused once that is past midnight), or none to wake it.",
        },
        cycle: {
          type: "string",
          description:
            "Plan the tasks in a cycle: current, next, its number, or none to take them out.",
        },
        estimate: {
          type: "integer",
          minimum: 0,
          maximum: 64,
          description: "Points of effort, 0 to 64; null clears it.",
        },
        for: {
          type: "string",
          description:
            "The person the work is for, who is owed it: a name or id; null or none clears it. Look people up with sona_people.",
        },
        expected_revision: {
          type: "integer",
          description:
            "Refuse unless the one task named is still at this revision, from a read made before deciding the change.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["tasks"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "update",
      ...assigned("--title", text(input, "title")),
      ...fieldFlags(input),
      ...assigned("--add-label", text(input, "add_labels")),
      ...assigned("--remove-label", text(input, "remove_labels")),
      ...assigned("--snooze-until", text(input, "snooze_until")),
      ...assigned("--cycle", text(input, "cycle")),
      ...nullable("--parent", input, "parent", "none"),
      ...(input["estimate"] === null ? ["--estimate=none"] : assigned("--estimate", count(input, "estimate"))),
      ...nullable("--for", input, "for", "none"),
      ...assigned("--expected-revision", count(input, "expected_revision")),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      ...tasks(input, "tasks"),
    ],
  },
  {
    name: "sona_work_claim",
    title: "Start a Sona task",
    description: `Start a Todo or Backlog task before working on it: it moves to In progress with you shown working it, and its owner stays who it was. Claiming a task you already work changes nothing. Refused when another agent works it, or when it is in progress without you, still in triage, archived or closed, so two agents cannot both start it. dry_run:true shows the change, or the refusal, without writing. ${WRITES}`,
    mutates: "changes",
    idempotent: true,
    inputSchema: {
      type: "object",
      properties: { task: TASK, dry_run: DRY_RUN, operation_id: OPERATION_ID },
      required: ["task"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "claim",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "task", true),
    ],
  },
  {
    name: "sona_work_done",
    title: "Finish Sona tasks",
    description: `Mark tasks done. The meeting commitment a task came from closes with it. evidence keeps a link, such as a pull request, with the task as evidence; any other line is added to its details. dry_run:true shows the change without writing. ${WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        tasks: TASKS,
        evidence: {
          type: "string",
          description:
            "A link (http, https or file) showing the work is done, kept with the task as evidence, or one line added to its details. One task only.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["tasks"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "done",
      ...assigned("--evidence", text(input, "evidence")),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      ...tasks(input, "tasks"),
    ],
  },
  {
    name: "sona_subtask_create",
    title: "Make Sona sub-tasks",
    description: `Make one sub-task under a task for each title, or with from_checklist:true one for each open "- [ ]" line of the parent's description, which then leaves the description. Each takes the parent's project, milestone and priority unless priority is given; the owner, left out, is the user when the parent is theirs, else the owner its other sub-tasks share, else nobody. dry_run:true shows them without writing. ${WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        parent: { ...TASK, description: `The parent. ${TASK.description}` },
        titles: {
          type: "array",
          items: { type: "string" },
          minItems: 1,
          description: "One title per sub-task. Leave out with from_checklist.",
        },
        from_checklist: {
          type: "boolean",
          description: "Make the sub-tasks from the open checklist lines of the parent's description instead of titles.",
        },
        owner: FIELDS.owner,
        priority: FIELDS.priority,
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["parent"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "subtask",
      ...assigned("--owner", text(input, "owner")),
      ...assigned("--priority", text(input, "priority")),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...(flag(input, "from_checklist") ? ["--from-checklist"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "parent", true),
      ...(input.titles === undefined ? [] : strings(input, "titles")),
    ],
  },
  {
    name: "sona_work_copy",
    title: "Copy a Sona task",
    description: `Copy a task beside it, under the same parent, with its title, description, status, priority, project, milestone, owner, due date, labels, repeat, estimate and cycle while that cycle runs. with_subtasks:true copies its sub-tasks too, each under its parent's copy. The copy comes first in tasks. dry_run:true shows the copies without writing. ${WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        task: TASK,
        with_subtasks: { type: "boolean", description: "Copy its sub-tasks too." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["task"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "copy",
      ...(flag(input, "with_subtasks") ? ["--with-subtasks"] : []),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "task", true),
    ],
  },
  {
    name: "sona_work_react",
    title: "React in Sona",
    description: `Put an emoji reaction on a comment (by the id sona_comment_list gives) or a task, or take yours off with remove:true; reacting twice with one emoji changes nothing. A thumbs up acknowledges a comment without a reply. Answers with every reaction on it and who put each there. Comments on meetings are not reachable. ${WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        comment: { type: "string", description: "The comment's id. Give this or task." },
        task: { ...TASK, description: `The task. Give this or comment. ${TASK.description}` },
        emoji: { type: "string", description: "One emoji." },
        remove: { type: "boolean", description: "Take your reaction off instead." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["emoji"],
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const comment = text(input, "comment");
      const task = text(input, "task");
      if ((comment === null) === (task === null)) {
        throw new SonaInputError("Give exactly one of comment or task.");
      }
      return [
        "work",
        "react",
        ...(flag(input, "remove") ? ["--remove"] : []),
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        "--",
        comment ?? task ?? "",
        text(input, "emoji", true),
      ];
    },
  },
  {
    name: "sona_comment_list",
    title: "Read comments in Sona",
    description:
      "Read the comment threads on a task, a project, a milestone, a meeting, a note, an initiative or an update, oldest first: name exactly one of task, project (with milestone for one of its milestones), meeting, note, initiative or update (a project's or an initiative's). A personal document's threads show only when it is shared with you. Each comment carries its id, author (me, sona or an agent by name), Markdown body, when it was written, edited and resolved, and its replies. A task's comment also carries link, the sona:// address the app's Copy link gives, which opens the task scrolled to that comment. A deleted comment keeps its place with body null while it has replies. Pass next_cursor back as cursor for the next page.",
    inputSchema: {
      type: "object",
      properties: {
        task: TASK,
        ...COMMENT_ON,
        limit: {
          ...LIMIT,
          description: "How many threads to return. Sona defaults to 50 and caps at 100.",
        },
        cursor: {
          type: "string",
          description: "The next_cursor of the page before.",
        },
      },
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const on = commentOn(input);
      return [
        "work",
        "comments",
        ...on.flags,
        ...assigned("--limit", count(input, "limit")),
        ...assigned("--cursor", text(input, "cursor")),
        ...assigned("--agent", agent ?? null),
        "--json",
        "--",
        ...on.task,
      ];
    },
  },
  {
    name: "sona_comment_save",
    title: "Comment in Sona",
    description: `Without id, add a comment to a task, a project (with milestone, one of its milestones), a meeting, a note, an initiative or an update: name exactly one of task, project, meeting, note, initiative or update. With reply_to, answer in that comment's thread (a reply to a reply joins the thread's first comment). With id, change the body of a comment you wrote; leave out what it is on and reply_to. The comment is shown as yours. Use it to say what you are doing on a task you claimed, what you found and what is left. The answer's comment carries link on a task, the sona:// address to hand the user. A meeting the user keeps on this Mac answers not_found. dry_run:true shows it without writing. ${COMMENT_WRITES} Agents may comment whether their changes apply or wait for the user.`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        id: { ...COMMENT, description: `The comment to change. ${COMMENT.description}` },
        task: { ...TASK, description: `The task to comment on, when id is left out. ${TASK.description}` },
        ...COMMENT_ON,
        reply_to: {
          ...COMMENT,
          description: `Reply in this comment's thread. ${COMMENT.description}`,
        },
        body: { type: "string", description: "The comment, in Markdown." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["body"],
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const id = text(input, "id");
      const body = text(input, "body", true);
      const dryRun = flag(input, "dry_run") ? ["--dry-run"] : [];
      if (id !== null) {
        if (
          ["task", "project", "milestone", "meeting", "note", "initiative", "update", "reply_to"].some(
            (key) => text(input, key) !== null,
          )
        ) {
          throw new SonaInputError("id changes a comment; leave what it is on and reply_to out.");
        }
        return [
          "work",
          "comment-edit",
          `--body=${body}`,
          ...dryRun,
          ...writing(input, agent),
          "--json",
          "--",
          id,
        ];
      }
      const on = commentOn(input);
      return [
        "work",
        "comment",
        "add",
        ...on.flags,
        `--body=${body}`,
        ...assigned("--reply-to", text(input, "reply_to")),
        ...dryRun,
        ...writing(input, agent),
        "--json",
        "--",
        ...on.task,
      ];
    },
  },
  {
    name: "sona_comment_resolve",
    title: "Resolve a Sona comment thread",
    description: `Resolve the thread a comment is in, or reopen it with reopen:true. Any comment in the thread names it. dry_run:true shows the change without writing. ${COMMENT_WRITES} Unless the user lets agents' changes apply in Settings > Agents, Sona may refuse it.`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        id: COMMENT,
        reopen: { type: "boolean", description: "Reopen a resolved thread instead." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "comment-resolve",
      ...(flag(input, "reopen") ? ["--reopen"] : []),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "id", true),
    ],
  },
  {
    name: "sona_comment_delete",
    title: "Delete a Sona comment",
    description: `Delete a comment you wrote. Its body is gone; replies under it stay, under a deleted marker. dry_run:true shows the comment without deleting it. ${COMMENT_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        id: COMMENT,
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "comment-delete",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "id", true),
    ],
  },
  {
    name: "sona_task_attach",
    title: "Attach a file or link to a Sona task",
    description: `Attach a file or a link to a task: exactly one of path or url. A file is copied into Sona (at most 50 MB); a link must start with http://, https://, mailto: or sona://. Attaching the same file or link to the same task again answers the one already there with replayed:true; metadata given then replaces its metadata. comment puts it on one of the task's comments (an id from sona_comment_list), where the app shows it under that comment. Attach what you made for the task, such as a report, a screenshot or a pull request link; never attach secrets, keys, tokens or credentials. dry_run:true checks the file or link and writes nothing. ${COMMENT_WRITES} Agents may attach whether their changes apply or wait for the user.`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        task: TASK,
        path: {
          type: "string",
          description: "The absolute path of a file to copy in. A folder is refused.",
        },
        url: {
          type: "string",
          description: "A link: http, https, mailto or sona.",
        },
        title: {
          type: "string",
          description: "Shown instead of the file's name or the link.",
        },
        subtitle: { type: "string", description: "A second line under the title." },
        metadata: {
          type: "array",
          items: { type: "string" },
          description:
            "Key-value facts to keep on it, each KEY=VALUE, such as status=green or build=812.",
        },
        comment: {
          type: "string",
          description: "The id of a comment on the task to put it on.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["task"],
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const path = text(input, "path");
      const url = text(input, "url");
      if ((path === null) === (url === null)) {
        throw new SonaInputError("Give exactly one of path or url.");
      }
      return [
        "work",
        "attach",
        ...assigned("--title", text(input, "title")),
        ...assigned("--subtitle", text(input, "subtitle")),
        ...metadata(input),
        ...assigned("--comment", text(input, "comment")),
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        "--",
        text(input, "task", true),
        path ?? url ?? "",
      ];
    },
  },
  {
    name: "sona_task_attachments",
    title: "Read a Sona task's attachments",
    description:
      "Read a task's attachments, oldest first: each one's id, kind (file, image or link), title, subtitle, the link or the absolute path of Sona's copy of the file, its original name, type, size and sha256, its key-value metadata, the comment it is on (comment_id, absent for one on the task), when it was attached and by whom (me, sona or an agent by name).",
    inputSchema: {
      type: "object",
      properties: { task: TASK },
      required: ["task"],
      additionalProperties: false,
    },
    argv: (input) => ["work", "attachments", "--json", "--", text(input, "task", true)],
  },
  {
    name: "sona_task_detach",
    title: "Remove an attachment from a Sona task",
    description: `Remove an attachment you attached; Sona's copy of a file is deleted with it. dry_run:true shows the attachment without removing it. ${COMMENT_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        task: TASK,
        id: ATTACHMENT,
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["task", "id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "detach",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "task", true),
      text(input, "id", true),
    ],
  },
  {
    name: "sona_work_triage",
    title: "Triage Sona tasks",
    description: `Decide on work Sona pulled out of meetings. accept moves triage items to Todo with Sona's suggested owner, due day and project unless ignore_suggestions is true. decline cancels them and sets their meeting commitments aside; reason is kept in each task's history. duplicate marks one task a duplicate of another (of), moving its quotes and links there. Items not in triage are left alone and listed under skipped. dry_run:true previews any decision without writing. ${WRITES}`,
    mutates: "changes",
    idempotent: true,
    inputSchema: {
      type: "object",
      properties: {
        tasks: {
          ...TASKS,
          description: `${TASKS.description} duplicate takes one.`,
        },
        decision: {
          type: "string",
          enum: ["accept", "decline", "duplicate"],
          description: "What to do with them.",
        },
        of: {
          ...TASK,
          description: `For duplicate: the task they repeat. ${TASK.description}`,
        },
        ignore_suggestions: {
          type: "boolean",
          description: "For accept: leave owner, due day and project as they are.",
        },
        reason: {
          type: "string",
          description: "For decline: why, kept in each task's history.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["tasks", "decision"],
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const decision = text(input, "decision", true);
      const common = [
        ...writing(input, agent),
        "--json",
      ];
      switch (decision) {
        case "accept":
          return [
            "work",
            "accept",
            ...(flag(input, "ignore_suggestions") ? ["--ignore-suggestions"] : []),
            ...(flag(input, "dry_run") ? ["--dry-run"] : []),
            ...common,
            "--",
            ...tasks(input, "tasks"),
          ];
        case "decline":
          return [
            "work",
            "decline",
            ...(flag(input, "dry_run") ? ["--dry-run"] : []),
            ...assigned("--reason", text(input, "reason")),
            ...common,
            "--",
            ...tasks(input, "tasks"),
          ];
        case "duplicate":
          return [
            "work",
            "duplicate",
            `--of=${text(input, "of", true)}`,
            ...(flag(input, "dry_run") ? ["--dry-run"] : []),
            ...common,
            "--",
            ...tasks(input, "tasks"),
          ];
        default:
          throw new SonaInputError("decision must be accept, decline or duplicate.");
      }
    },
  },
  archiving("archive", "Archive Sona tasks", "Hide tasks from every list without changing their status."),
  archiving("restore", "Restore Sona tasks", "Bring archived tasks back into their lists, or deleted tasks out of the bin as they were. One call restores from one place."),
  {
    name: "sona_work_move",
    title: "Move Sona tasks in the manual order",
    description: `Move tasks in the manual order lists show with order_by manual: to the top, to the bottom, or just before or after another task. The tasks keep their order among themselves, and nothing else about them changes. dry_run:true shows where they would go without writing. ${WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        tasks: TASKS,
        to: {
          type: "string",
          enum: ["top", "bottom", "before", "after"],
          description: "Where they go; before and after need anchor.",
        },
        anchor: { ...TASK, description: "For before or after: the task they go beside, S-12 or its id." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["tasks", "to"],
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const to = text(input, "to", true);
      const beside = to === "before" || to === "after";
      return [
        "work",
        "move",
        ...(beside ? [`--${to}`, text(input, "anchor", true)] : [`--${to}`]),
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        "--",
        ...tasks(input, "tasks"),
      ];
    },
  },
  ...lifecycleTools(),
  linking("relate", "Link Sona tasks", "Link two tasks. Linking them again returns the link already there."),
  linking("unrelate", "Unlink Sona tasks", "Remove a link between two tasks."),
  {
    name: "sona_cycle_list",
    title: "Read Sona cycles",
    description:
      "Read the tracker's cycles: how many weeks each runs, the weekday it starts, the cooldown weeks between cycles, how many are planned ahead, whether started (auto_add_started) and done (auto_add_completed) work with no cycle joins one by itself, and capacity, the tasks a cycle usually finishes (the mean done of the last three ended cycles, null until that mean reaches one task; compare it with an upcoming cycle's scope), then every cycle with its number, name, description, state (past, current or upcoming), first and last day, scope (tasks planned in it and not dropped), started, done and, once ended, success (done counts 100, started 25, over scope). With cycle, read that one cycle's scope, started and done as each of its days ended, target (where an even pace would have done by each day of the cycle, flat on weekends), and how many tasks were carried over unfinished from earlier cycles. With ics:true, calendar holds every cycle as an iCalendar file's text for a calendar app. Unfinished work moves to the new cycle by itself when one starts.",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        cycle: {
          type: "string",
          description: "One cycle to read day by day: current, next, or its number.",
        },
        ics: {
          type: "boolean",
          description: "Also answer every cycle as iCalendar text in calendar. Leave cycle out.",
        },
      },
      additionalProperties: false,
    },
    argv: (input) => {
      const cycle = text(input, "cycle");
      const ics = flag(input, "ics");
      if (cycle !== null && ics) throw new SonaInputError("ics lists every cycle; leave cycle out.");
      if (cycle !== null) return ["work", "cycle", "--json", "--", cycle];
      return ["work", "cycles", ...(ics ? ["--ics"] : []), "--json"];
    },
  },
  {
    name: "sona_cycle_save",
    title: "Change Sona cycles",
    description: `Change how cycles run, or one cycle. One kind of change per call: weeks, start_weekday, cooldown_weeks, upcoming, auto_add_started and auto_add_completed set how every cycle runs (leave cycle out; fields left out stay); name, start and end rename or move one cycle; start_today:true starts the first upcoming cycle, or cycle, today; rollover:true moves cycle's unfinished work into the cycle under way. Answers with every cycle as sona_cycle_list reads them. ${PLANNING_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        cycle: {
          type: "string",
          description: "The cycle to change: current, next, or its number.",
        },
        name: {
          type: "string",
          description: "The cycle's name. null clears it.",
        },
        details: {
          type: "string",
          description: "The cycle's goal or description. null clears it.",
        },
        start: {
          type: "string",
          description: "The cycle's first day, YYYY-MM-DD. Only a cycle not yet started moves.",
        },
        end: { type: "string", description: "The cycle's last day, YYYY-MM-DD." },
        start_today: { type: "boolean", description: "Start the cycle today." },
        rollover: {
          type: "boolean",
          description: "Move the cycle's unfinished work into the cycle under way.",
        },
        weeks: {
          type: "integer",
          minimum: 1,
          maximum: 8,
          description: "How many weeks every cycle runs.",
        },
        start_weekday: {
          type: "integer",
          minimum: 1,
          maximum: 7,
          description: "The weekday cycles start on: 1 for Monday through 7 for Sunday.",
        },
        cooldown_weeks: {
          type: "integer",
          minimum: 0,
          maximum: 4,
          description: "Weeks off between cycles.",
        },
        upcoming: {
          type: "integer",
          minimum: 1,
          maximum: 15,
          description: "How many cycles to plan ahead.",
        },
        auto_add_started: {
          type: "boolean",
          description: "Started work with no cycle joins the cycle under way, or the next in a cooldown.",
        },
        auto_add_completed: {
          type: "boolean",
          description: "Done work with no cycle joins the cycle under way, or the last one in a cooldown.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const cycle = text(input, "cycle");
      const settings = [
        ...assigned("--weeks", count(input, "weeks")),
        ...assigned("--start-weekday", count(input, "start_weekday")),
        ...assigned("--cooldown", count(input, "cooldown_weeks")),
        ...assigned("--upcoming", count(input, "upcoming")),
        ...(input.auto_add_started === undefined
          ? []
          : [`--auto-add-started=${flag(input, "auto_add_started")}`]),
        ...(input.auto_add_completed === undefined
          ? []
          : [`--auto-add-completed=${flag(input, "auto_add_completed")}`]),
      ];
      const edit = [
        ...nullable("--name", input, "name", "none"),
        ...nullable("--details", input, "details", "none"),
        ...assigned("--start", text(input, "start")),
        ...assigned("--end", text(input, "end")),
      ];
      const startToday = flag(input, "start_today");
      const rollover = flag(input, "rollover");
      const kinds = [settings.length > 0, edit.length > 0, startToday, rollover];
      if (kinds.filter(Boolean).length > 1) {
        throw new SonaInputError(
          "Pass one kind of change: settings (weeks, start_weekday, cooldown_weeks, upcoming, auto_add_started, auto_add_completed), name/start/end, start_today or rollover.",
        );
      }
      const tail = [
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
      ];
      if (settings.length > 0) {
        if (cycle !== null) {
          throw new SonaInputError(
            "weeks, start_weekday, cooldown_weeks, upcoming, auto_add_started and auto_add_completed apply to every cycle; leave cycle out.",
          );
        }
        return ["work", "cycle-settings", ...settings, ...tail];
      }
      if (startToday) {
        return ["work", "cycle-start-today", ...tail, ...(cycle === null ? [] : ["--", cycle])];
      }
      if (cycle === null) throw new SonaInputError("cycle is required.");
      return rollover
        ? ["work", "cycle-rollover", ...tail, "--", cycle]
        : ["work", "cycle-save", ...edit, ...tail, "--", cycle];
    },
  },
  {
    name: "sona_work_labels",
    title: "List Sona labels",
    description:
      "List the tracker's labels with their ids, colors (hue in degrees), descriptions, groups (group_multi true when a task may carry several of the group), scope (all, tasks or projects) and revisions.",
    optIn: true,
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "labels", "--json"],
  },
  {
    name: "sona_work_label_save",
    title: "Save a Sona label",
    description: `Create a label, or rename, recolor or describe one. Saving a name that exists changes that label; label renames another label to name. A description tells people and Sona's label suggestions what the label is for. ${WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        name: { type: "string", description: "The label's name." },
        label: {
          type: "string",
          description: "The label to rename to name, by name or id.",
        },
        hue: {
          type: "integer",
          minimum: 0,
          maximum: 360,
          description: "Its color as degrees on the color wheel. Chosen from the name when left out.",
        },
        description: {
          type: "string",
          description: "What the label is for; it guides label suggestions. Empty or null clears it.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["name"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "label-save",
      ...assigned("--label", text(input, "label")),
      ...assigned("--hue", count(input, "hue")),
      ...nullable("--description", input, "description", "none"),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "name", true),
    ],
  },
  {
    name: "sona_work_label_delete",
    title: "Delete a Sona label",
    description: `Delete a label. Its tasks lose only that label. ${WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        label: { type: "string", description: "The label's name or id." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["label"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "label-delete",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "label", true),
    ],
  },
  {
    name: "sona_work_label_group",
    title: "Group a Sona label",
    description: `Put a label in a label group, or take it out of its group with group none. A task keeps one label per group unless the group allows several (multi: true): adding another label from a single-select group replaces the one it had. multi applies to the whole group. Moving a label into a group that allows one is refused while a task, project or initiative would hold two of its labels; the refusal names them. multi: false then keeps the first label by name on each, and so does switching a group back to one label; the answer lists the tasks, projects and initiatives that lost one. ${WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        label: { type: "string", description: "The label's name or id." },
        group: {
          type: "string",
          description: "The group's name, or none to take the label out of its group.",
        },
        multi: {
          type: "boolean",
          description: "true lets a task carry several labels of this group; false allows only one. Left out keeps the group's setting.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["label", "group"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "label-group",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...(input.multi === true ? ["--multi"] : []),
      ...(input.multi === false ? ["--single"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "label", true),
      text(input, "group") ?? "none",
    ],
  },
  {
    name: "sona_work_label_merge",
    title: "Merge Sona labels",
    description: `Merge one label into another: every task, project and initiative with the merged label gets the kept label instead, saved views, automations and templates that named it name the kept label, and the merged label is retired: it carries nothing and stays in the label list for history, where it can be restored. Refused when the kept label cannot go on those items, or when one would hold two labels from a group that allows one. ${WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        label: { type: "string", description: "The label to merge away, by name or id." },
        into: { type: "string", description: "The label that stays, by name or id." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["label", "into"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "label-merge",
      ...assigned("--into", text(input, "into", true)),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "label", true),
    ],
  },
  {
    name: "sona_work_label_retire",
    title: "Retire a Sona label",
    description: `Retire a label: tasks that have it keep it, and pickers and new tags leave it out. restore:true brings it back. ${WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        label: { type: "string", description: "The label's name or id." },
        restore: { type: "boolean", description: "Bring a retired label back." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["label"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "label-retire",
      ...(flag(input, "restore") ? ["--restore"] : []),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "label", true),
    ],
  },
  {
    name: "sona_work_label_scope",
    title: "Scope a Sona label",
    description: `Say what a label can go on: tasks, projects, or all (both). A tasks label cannot be put on a project and a projects label cannot be put on a task; narrowing a label already on the other kind is refused. ${WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        label: { type: "string", description: "The label's name or id." },
        scope: {
          type: "string",
          enum: ["all", "tasks", "projects"],
          description: "What it can go on.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["label", "scope"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "label-scope",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "label", true),
      text(input, "scope", true),
    ],
  },
  {
    name: "sona_work_templates",
    title: "List Sona task templates",
    description:
      "List task templates: each one's name, id, the title, details, priority, owner, project, labels, due offset in days and repeat a task made from it takes, its sub-task titles, and revision.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "templates", "--json"],
  },
  {
    name: "sona_work_template_save",
    title: "Save a Sona task template",
    description: `Create a task template, or change one: saving a name that exists changes that template; template renames another to name. Fields left out keep what the template had. ${WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        name: { type: "string", description: "The template's name." },
        template: {
          type: "string",
          description: "The template to rename to name, by name or id.",
        },
        title: {
          type: "string",
          description: "The task's title. Left out, the template's name.",
        },
        details: FIELDS.details,
        priority: FIELDS.priority,
        owner: FIELDS.owner,
        project: FIELDS.project,
        labels: FIELDS.labels,
        due_in_days: {
          type: "string",
          description: "Due this many days after the day the task is made, 0 to 3650; none clears it.",
        },
        repeat: FIELDS.repeat,
        subtasks: {
          type: "array",
          items: { type: "string" },
          description: "Sub-task titles, replacing the template's; an empty list clears them.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["name"],
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const subtasks = input.subtasks === undefined || input.subtasks === null
        ? null
        : z.array(z.string()).safeParse(input.subtasks);
      if (subtasks !== null && !subtasks.success) {
        throw new SonaInputError("subtasks must be a list of strings.");
      }
      const titles = subtasks === null ? [] : subtasks.data.filter((title) => title.trim() !== "");
      return [
        "work",
        "template-save",
        ...assigned("--template", text(input, "template")),
        ...cleared("--title", input, "title"),
        ...cleared("--details", input, "details"),
        ...assigned("--priority", text(input, "priority")),
        ...assigned("--owner", text(input, "owner")),
        ...assigned("--project", text(input, "project")),
        ...cleared("--labels", input, "labels"),
        ...assigned("--due-in", text(input, "due_in_days")),
        ...assigned("--repeat", text(input, "repeat")),
        ...(subtasks === null ? [] : titles.length === 0 ? ["--subtask="] : titles.map((title) => `--subtask=${title}`)),
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        "--",
        text(input, "name", true),
      ];
    },
  },
  {
    name: "sona_work_template_delete",
    title: "Delete a Sona task template",
    description: `Delete a task template. Tasks made from it stay. ${WRITES}`,
    mutates: "destroys",
    inputSchema: {
      type: "object",
      properties: {
        template: { type: "string", description: "The template's name or id." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["template"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "template-delete",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "template", true),
    ],
  },
  {
    name: "sona_work_template_use",
    title: "Make a Sona task from a template",
    description: `Make a task from a template with its fields, then its sub-tasks under it, which take the task's project, priority and owner. Retired or deleted labels and a project put away are left off. The same call on the same day makes the task once. ${WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        template: { type: "string", description: "The template's name or id." },
        title: { type: "string", description: "The task's title in place of the template's." },
        due: {
          type: "string",
          description: "The local day it is due in place of the template's: YYYY-MM-DD, today or tomorrow.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["template"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "template-use",
      ...assigned("--title", text(input, "title")),
      ...assigned("--due", text(input, "due")),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "template", true),
    ],
  },
  {
    name: "sona_work_remind",
    title: "Set a reminder on a Sona task, project, initiative or note",
    description: `Set when Sona reminds the user of a task, or of a project, initiative or note (exactly one of task, project, initiative, note), replacing any reminder it had, or clear it with when none. A project, initiative or note reminder lands in the inbox when its time comes. ${WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        task: TASK,
        project: { type: "string", description: "A project, by name or id, in place of a task." },
        initiative: { type: "string", description: "An initiative, by name or id, in place of a task." },
        note: { type: "string", description: "A note's id, in place of a task." },
        when: {
          type: "string",
          description:
            "A local time: 2026-11-12 09:00, tomorrow 9am, friday 3pm; a day alone means 17:00. none clears the reminder.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["when"],
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const task = text(input, "task");
      const named = (["project", "initiative", "note"] as const).flatMap((key) => {
        const value = text(input, key);
        return value === null ? [] : [`--${key}=${value}`];
      });
      if (named.length + (task === null ? 0 : 1) !== 1) {
        throw new SonaInputError("Name exactly one of task, project, initiative or note.");
      }
      return [
        "work",
        "remind",
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        ...named,
        "--",
        ...(task === null ? [] : [task]),
        text(input, "when", true),
      ];
    },
  },
  {
    name: "sona_work_reminders",
    title: "List Sona reminders",
    description:
      "List reminders, soonest first: on tasks under reminders, each with its task, time, who set it and whether Sona has shown it; on projects, initiatives and notes under subjects, each with its subject (kind, id, name). due:true lists only those whose time has come and that Sona has not shown yet. Reminders on work kept on this Mac are left out.",
    inputSchema: {
      type: "object",
      properties: {
        due: { type: "boolean", description: "Only reminders whose time has come." },
      },
      additionalProperties: false,
    },
    argv: (input) => ["work", "reminders", ...(flag(input, "due") ? ["--due"] : []), "--json"],
  },
  {
    name: "sona_updates_list",
    title: "Read Sona's feed of project updates",
    description:
      "One feed, newest first, of every update posted on a project (kind update, with project and update: health, body, author) and every weekly project digest (kind digest). Narrow it with project, initiative and label (comma-separated names or ids), health (on-track, at-risk, off-track; leaves digests out) and since (YYYY-MM-DD or 7d), or read a saved feed by name. A digest stays in while it covers a project asked for.",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        feed: { type: "string", description: "A saved feed, by name or id, in place of the filters." },
        project: { type: "string", description: "Projects, comma-separated names or ids." },
        initiative: { type: "string", description: "The projects of these initiatives, comma-separated." },
        label: { type: "string", description: "Projects with these labels, comma-separated." },
        health: { type: "string", description: "Healths, comma-separated: on-track, at-risk, off-track." },
        since: { type: "string", description: "Only since this day: YYYY-MM-DD, or 7d." },
        limit: { type: "integer", minimum: 1, maximum: 500, description: "At most this many. Default 50." },
      },
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "updates",
      ...assigned("--feed", text(input, "feed")),
      ...feedFilter(input),
      ...assigned("--limit", count(input, "limit")),
      "--json",
    ],
  },
  {
    name: "sona_feed_list",
    title: "List Sona's saved update feeds",
    description: "List saved feeds of project updates: id, name and the project, initiative and label ids and healths they narrow to, and where they start: since_ms, a fixed day, or since_days, that many days back from each read.",
    optIn: true,
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "feeds", "--json"],
  },
  {
    name: "sona_feed_save",
    title: "Save a Sona update feed",
    description: `Save the filters sona_updates_list takes under a name, as a feed the Updates page and sona_updates_list read. A feed with that name, or the one feed names, changes. ${ORGANIZE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        name: { type: "string", description: "The feed's name." },
        feed: { type: "string", description: "The feed to rename or refill, by name or id." },
        project: { type: "string", description: "Projects, comma-separated names or ids." },
        initiative: { type: "string", description: "The projects of these initiatives, comma-separated." },
        label: { type: "string", description: "Projects with these labels, comma-separated." },
        health: { type: "string", description: "Healths, comma-separated: on-track, at-risk, off-track." },
        since: { type: "string", description: "Only since this day, YYYY-MM-DD, or over the last N days, Nd, counted back from each time the feed is read." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["name"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "feed-save",
      ...assigned("--feed", text(input, "feed")),
      ...feedFilter(input),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "name", true),
    ],
  },
  {
    name: "sona_feed_delete",
    title: "Delete a Sona update feed",
    description: `Delete a saved feed of updates. The updates stay. ${ORGANIZE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        feed: { type: "string", description: "The feed, by name or id." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["feed"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "feed-delete",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "feed", true),
    ],
  },
  {
    name: "sona_work_views",
    title: "List saved Sona views",
    description:
      "List saved task views with their filters, layout, grouping, order and its direction (order_direction), whether work with no priority comes first, icon, the project whose page shows it (project_id, null for the Tasks page), and a sona://tasks?view= link (link) that opens it in Sona.",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        project: { ...PROJECT, description: `Only the views on this project's page. ${PROJECT.description}` },
      },
      additionalProperties: false,
    },
    argv: (input) => ["work", "views", ...assigned("--project", text(input, "project")), "--json"],
  },
  {
    name: "sona_work_view_save",
    title: "Save a Sona view",
    description: `Save named task filters the app shows as a view and sona_work_list reads with view. Saving a name that exists changes that view; filters given replace the ones it had. ${WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        name: { type: "string", description: "The view's name." },
        view: {
          type: "string",
          description: "The view to rename to name, by name or id.",
        },
        status: {
          type: "string",
          description:
            "Comma-separated: triage, backlog, todo, in_progress, done, canceled, duplicate, open, closed or all.",
        },
        side: WORK_SIDE,
        owner: {
          type: "string",
          description:
            "People by name or id, comma-separated. me or nobody work too, on their own and without side.",
        },
        project: { type: "string", description: "Projects by name or id, comma-separated." },
        label: { type: "string", description: "Labels by name or id, comma-separated." },
        priority: {
          type: "string",
          description: "Comma-separated: urgent, high, medium, low or none.",
        },
        due: DUE_WINDOWS,
        search: { type: "string", description: "Words in the title, details or comments." },
        layout: { type: "string", enum: ["list", "board"], description: "How the app shows it." },
        group_by: {
          type: "string",
          enum: ["status", "owner", "project", "meeting", "due", "priority", "cycle", "label", "milestone", "none"],
          description: "How the app groups it. With label, a task with two labels sits in both groups.",
        },
        order_by: {
          type: "string",
          enum: ["priority", "due", "updated", "created", "status", "manual"],
          description: "How the app orders it.",
        },
        show_empty_groups: { type: "boolean", description: "Show groups that hold no tasks." },
        show_sub_tasks: { type: "boolean", description: "Show sub-tasks as rows of their own." },
        sub_group_by: {
          type: "string",
          enum: ["status", "owner", "project", "meeting", "due", "priority", "cycle", "label", "milestone", "none"],
          description: "The board's swimlanes: one row of columns per group; none for a single row.",
        },
        hidden_columns: {
          type: "array",
          items: { type: "string" },
          description:
            "Board columns to leave out, by group key: the grouping, a colon and the group, such as status:done, priority:4 or label:<id>. An empty list shows them all.",
        },
        properties: {
          type: "array",
          items: { type: "string" },
          description:
            "The properties each row shows, in order: id, priority, labels, project, owner, due, meeting or updated.",
        },
        filter: FILTER,
        order_dir: {
          type: "string",
          enum: ["asc", "desc", "natural"],
          description:
            "Which way order_by runs: priority desc is urgent first, due asc soonest first, updated and created desc newest first; natural for the order's own way.",
        },
        no_priority_first: {
          type: "boolean",
          description: "Ordered by priority, work with no priority comes first instead of last.",
        },
        nest_sub_tasks: {
          type: "boolean",
          description: "In a list, sub-tasks sit under their parent instead of in rows of their own.",
        },
        icon: {
          type: "string",
          description: "An SF Symbol shown beside the view's name, such as exclamationmark.triangle; empty clears it.",
        },
        on_project: {
          ...PROJECT,
          description: `Show the view on this project's page instead of the Tasks page; none moves it back. ${PROJECT.description}`,
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["name"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "view-save",
      ...assigned("--view", text(input, "view")),
      ...assigned("--status", text(input, "status")),
      ...scopeFlags(input),
      ...assigned("--layout", text(input, "layout")),
      ...assigned("--group-by", text(input, "group_by")),
      ...assigned("--order-by", text(input, "order_by")),
      ...(input.show_empty_groups === undefined
        ? []
        : [`--show-empty-groups=${flag(input, "show_empty_groups")}`]),
      ...(input.show_sub_tasks === undefined ? [] : [`--show-sub-tasks=${flag(input, "show_sub_tasks")}`]),
      ...assigned("--sub-group-by", text(input, "sub_group_by")),
      ...(input.hidden_columns === undefined
        ? []
        : Array.isArray(input.hidden_columns) && input.hidden_columns.length === 0
          ? ["--hidden-columns="]
          : [`--hidden-columns=${strings(input, "hidden_columns").join(",")}`]),
      ...(input.properties === undefined
        ? []
        : [`--properties=${strings(input, "properties").join(",")}`]),
      ...conditions(input),
      ...assigned("--order-dir", text(input, "order_dir")),
      ...(input.no_priority_first === undefined
        ? []
        : [`--no-priority-first=${flag(input, "no_priority_first")}`]),
      ...(input.nest_sub_tasks === undefined ? [] : [`--nest-sub-tasks=${flag(input, "nest_sub_tasks")}`]),
      ...cleared("--icon", input, "icon"),
      ...assigned("--on-project", text(input, "on_project")),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "name", true),
    ],
  },
  {
    name: "sona_work_view_delete",
    title: "Delete a saved Sona view",
    description: `Delete a saved view. No task changes. ${WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        view: { type: "string", description: "The view's name or id." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["view"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "view-delete",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "view", true),
    ],
  },
  {
    name: "sona_work_ask",
    title: "Ask Sona's conversations",
    description:
      "Ask a question over every retained meeting, what meetings left open, and dictations: \"what did Dana promise about pricing\", \"what did we decide on onboarding last week\". Returns the lines that answer it, numbered, each with who said it, where, when and a sona:// link, and read_as: the words, person and time the question was read as. Lines, not a written answer; meetings kept on this Mac are left out.",
    inputSchema: {
      type: "object",
      properties: {
        question: { type: "string", description: "The question, in plain words." },
      },
      required: ["question"],
      additionalProperties: false,
    },
    argv: (input) => ["work", "ask", "--json", "--", text(input, "question", true)],
  },
  {
    name: "sona_work_take",
    title: "Make tasks from Sona answer lines",
    description: `Ask the same question as sona_work_ask and make Triage tasks of the lines numbered in lines. Each task keeps its quote and where it was said; a line about something a meeting left open returns the task already following it. dry_run:true lists the tasks it would make, and the ones it would return, without writing. ${WRITES}`,
    mutates: "changes",
    idempotent: true,
    inputSchema: {
      type: "object",
      properties: {
        question: {
          type: "string",
          description: "The question sona_work_ask answered, word for word.",
        },
        lines: {
          type: "string",
          description: "Line numbers from that answer, comma-separated: 1,3.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["question", "lines"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "ask",
      `--take=${tasks(input, "lines").join(",")}`,
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "question", true),
    ],
  },
  {
    name: "sona_work_say",
    title: "Change Sona tasks in words",
    description: `Change tasks by saying the change: "push everything not urgent to monday", "move Dana's tasks to next week", "mark everything in triage for launch done", "archive canceled tasks". Sona reads it with a fixed grammar, never a model, and refuses words it cannot read. Without a who, it means the user's own open work. dry_run:true returns each task's from and to without writing; run it first. ${WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        words: { type: "string", description: "The change, in plain words." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["words"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "say",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "words", true),
    ],
  },
  {
    name: "sona_work_watches",
    title: "List Sona watches",
    description:
      "List the topics Sona listens for, each with the last lines that said it in a meeting or dictation.",
    optIn: true,
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "watches", "--json"],
  },
  {
    name: "sona_work_watch",
    title: "Watch a topic in Sona",
    description: `Listen for a word or phrase: when a processed meeting or a dictation says it, Sona notifies the user once, with the line. person limits it to what one person says. stop:true stops watching it. dry_run:true returns the watch it would save or stop, with the lines it would already have heard, without writing. ${WRITES}`,
    mutates: "changes",
    idempotent: true,
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        topic: { type: "string", description: "The word or phrase." },
        person: {
          type: "string",
          description: "Only when this person says it: a name or id from sona_people.",
        },
        stop: { type: "boolean", description: "Stop watching topic." },
        dry_run: DRY_RUN,
      },
      required: ["topic"],
      additionalProperties: false,
    },
    argv: (input) => {
      const dryRun = flag(input, "dry_run") ? ["--dry-run"] : [];
      return flag(input, "stop")
        ? ["work", "unwatch", ...dryRun, "--json", "--", text(input, "topic", true)]
        : [
            "work",
            "watch",
            ...assigned("--person", text(input, "person")),
            ...dryRun,
            "--json",
            "--",
            text(input, "topic", true),
          ];
    },
  },
  {
    name: "sona_project_list",
    title: "List Sona projects",
    description:
      "List the projects the Projects page shows, by name: each one's id, summary, lead, members, status (backlog, planned, active, paused, completed or canceled) and status_name, priority, start and target days, colour, icon, labels, links, open and done task counts, milestone count, latest_update_at_ms, whether it was put away, the initiative it sits in, and revision. all:true includes projects put away; trashed:true lists only the projects in the bin, deleted less than 30 days ago. update_before keeps the projects whose latest update was posted before that day, or that have none. link keeps projects that wait on another (blocked), that another waits on (blocking), or with a broken dependency on either side (broken). initiative keeps the projects in that initiative, or in none. health keeps projects by their latest update's health; outdated means no update, or one older than the project's update cadence. label keeps projects with that label. group_by and order_by arrange the list; order_by manual is the drag order.",
    inputSchema: {
      type: "object",
      properties: {
        all: { type: "boolean", description: "Include projects that were put away." },
        trashed: {
          type: "boolean",
          description:
            "List only the projects in the bin, which sona_project_delete restore:true brings back.",
        },
        update_before: {
          type: "string",
          description: "A local day, YYYY-MM-DD: only projects whose latest update was posted before it, or that have none.",
        },
        link: {
          type: "string",
          enum: ["blocked", "blocking", "broken"],
          description: "Only projects that wait on another, that another waits on, or with a broken dependency.",
        },
        initiative: {
          type: "string",
          description: "An initiative, by name or id from sona_initiative_list: only its projects. none keeps the projects in no initiative.",
        },
        health: {
          type: "string",
          enum: ["any", "on-track", "at-risk", "off-track", "outdated"],
          description: "Only projects with this health.",
        },
        label: { type: "string", description: "Only projects with this label, by name; any for all." },
        group_by: {
          type: "string",
          enum: ["status", "lead", "priority", "quarter", "health", "initiative", "label", "none"],
          description: "How the list groups projects; a label puts a project under each of its labels.",
        },
        order_by: {
          type: "string",
          enum: ["manual", "status", "priority", "name", "start", "target", "created", "updated"],
          description: "The order of the list; manual is the drag order. Without it the list keeps its saved or default order.",
        },
        view: {
          type: "string",
          description:
            "A saved project view, by name or id from sona_project_view_list: only the projects it keeps, with groups listing them by the view's grouping.",
        },
      },
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "projects",
      ...(flag(input, "all") ? ["--all"] : []),
      ...(flag(input, "trashed") ? ["--trashed"] : []),
      ...assigned("--update-before", text(input, "update_before")),
      ...assigned("--link", text(input, "link")),
      ...assigned("--initiative", text(input, "initiative")),
      ...assigned("--health", text(input, "health")),
      ...assigned("--label", text(input, "label")),
      ...assigned("--group-by", text(input, "group_by")),
      ...assigned("--order-by", text(input, "order_by")),
      ...assigned("--view", text(input, "view")),
      "--json",
    ],
  },
  {
    name: "sona_project_view_list",
    title: "List saved Sona project views",
    description:
      "List the saved views of the Projects page: each one's id, name, icon, filter (status, overdue_only, mine_only, update_before, link, initiative), layout (list, board, timeline), group_by (status, lead, priority, quarter, none), revision and a sona://projects?view= link.",
    optIn: true,
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "project-views", "--json"],
  },
  {
    name: "sona_project_view_save",
    title: "Save a Sona project view",
    description: `Save named project filters the Projects page shows as a tab and sona_project_list reads with view. Saving a name that exists changes that view; fields left out keep what it had. ${PLANNING_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        name: { type: "string", description: "The view's name." },
        view: { type: "string", description: "The project view to rename to name, by name or id." },
        icon: { type: "string", description: "An SF Symbol shown beside its name; empty clears it." },
        status: {
          type: "string",
          enum: ["any", "backlog", "planned", "active", "paused", "completed", "canceled"],
          description: "Only projects in this status.",
        },
        overdue: { type: "boolean", description: "Only projects with an open task past its due day." },
        mine: { type: "boolean", description: "Only projects with open work the user owns." },
        update_before: {
          type: "string",
          description: "Only projects whose latest update is older than 1w, 2w or 1m, or from before a day (YYYY-MM-DD), and those with none; any for all.",
        },
        link: { type: "string", enum: ["any", "blocked", "blocking", "broken"], description: "Only projects on that side of a dependency." },
        initiative: { ...INITIATIVE, description: `Only its projects; none for projects in no initiative, any for all. ${INITIATIVE.description}` },
        layout: { type: "string", enum: ["list", "board", "timeline"], description: "How the Projects page shows it." },
        group_by: {
          type: "string",
          enum: ["status", "lead", "priority", "quarter", "health", "initiative", "label", "none"],
          description: "How it groups projects; quarter is the target day's.",
        },
        health: { type: "string", enum: ["any", "on-track", "at-risk", "off-track", "outdated"], description: "Only projects with this health." },
        label: { type: "string", description: "Only projects with this label, by name or id; any for all." },
        order_by: {
          type: "string",
          enum: ["manual", "status", "priority", "name", "start", "target", "created", "updated"],
          description: "The order the view lists projects in; manual is the drag order. Left out, the view keeps its order.",
        },
        reverse: { type: "boolean", description: "Order descending instead of ascending." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["name"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "project-view-save",
      ...assigned("--view", text(input, "view")),
      ...cleared("--icon", input, "icon"),
      ...assigned("--status", text(input, "status")),
      ...(input.overdue === undefined ? [] : [`--overdue=${flag(input, "overdue")}`]),
      ...(input.mine === undefined ? [] : [`--mine=${flag(input, "mine")}`]),
      ...assigned("--update-before", text(input, "update_before")),
      ...assigned("--link", text(input, "link")),
      ...assigned("--initiative", text(input, "initiative")),
      ...assigned("--layout", text(input, "layout")),
      ...assigned("--group-by", text(input, "group_by")),
      ...assigned("--health", text(input, "health")),
      ...assigned("--label", text(input, "label")),
      ...assigned("--order-by", text(input, "order_by")),
      ...(input.reverse === undefined ? [] : [`--reverse=${flag(input, "reverse")}`]),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "name", true),
    ],
  },
  {
    name: "sona_project_view_delete",
    title: "Delete a saved Sona project view",
    description: `Delete a saved project view. No project changes. ${PLANNING_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        view: { type: "string", description: "The project view's name or id." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["view"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "project-view-delete",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "view", true),
    ],
  },
  {
    name: "sona_project_detail",
    title: "Read a Sona project's progress",
    description:
      "Read one project from the Projects page: its fields, the latest update with its health, update_missing when an active project has gone a cycle and three days without one, progress (scope, started, done, percent complete with done counting 100 and started 25, weekly history, and the predicted finish with optimistic and pessimistic days, null until there is enough history), each milestone's progress in order, with next_open on the first one not complete, sources: the notes, meetings and links linked to it, each with its kind, id, title, at_ms and available (false when it cannot be opened, such as a meeting kept on this Mac), and blocked_by and blocking: the projects it waits on and the ones waiting on it, each with dependency_id, project and broken (the blocker is open and ends after the blocked project starts).",
    inputSchema: {
      type: "object",
      properties: { project: PROJECT },
      required: ["project"],
      additionalProperties: false,
    },
    argv: (input) => ["work", "project", "--json", "--", text(input, "project", true)],
  },
  {
    name: "sona_project_history",
    title: "Read a Sona project's history",
    description:
      "Read what changed on a project, newest first: each entry's kind (title, status, statusName, lead, members, startDate, targetDate, priority, milestoneAdded, milestoneRemoved, milestoneTarget, blockedByAdded, blockedByRemoved, blockingAdded, blockingRemoved, initiative), its subject (the milestone, or the other project for a dependency), from and to with names resolved, and at_ms.",
    inputSchema: {
      type: "object",
      properties: {
        project: PROJECT,
        limit: {
          type: "integer",
          minimum: 1,
          maximum: 200,
          description: "How many entries to return, at most 200.",
        },
      },
      required: ["project"],
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "project-history",
      ...assigned("--limit", count(input, "limit")),
      "--json",
      "--",
      text(input, "project", true),
    ],
  },
  {
    name: "sona_project_save",
    title: "Save a Sona project",
    description: `Make a project, or change one. Saving a name no project has makes it; saving a name one has changes that one; project renames another project to name. Fields left out stay as they are; null clears one. ${PLANNING_WRITES} A call that changes nothing answers with operation_id null.`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        name: { type: "string", description: "The project's name." },
        project: {
          ...PROJECT,
          description: `The project to rename to name. ${PROJECT.description}`,
        },
        details: {
          type: "string",
          description: "Plain-text details. An empty string or null clears them.",
        },
        summary: {
          type: "string",
          description: "A short one-line summary shown under the name, apart from details. An empty string or null clears it.",
        },
        status: {
          type: "string",
          enum: ["backlog", "planned", "active", "paused", "completed", "canceled"],
          description: "Where the project stands.",
        },
        status_name: {
          type: "string",
          description:
            "A status name from sona_project_status_list; the project takes its category as status. null clears the name and keeps the category. Setting only status to another category clears the name.",
        },
        update_every: {
          type: "string",
          description:
            "Remind to post a project update every N weeks (e.g. 1w, 2w, up to 12w). none or null turns reminders off.",
        },
        update_hour: {
          type: "integer",
          minimum: 0,
          maximum: 23,
          description: "Local hour of day (0–23) when update reminders land. Defaults to 9.",
        },
        priority: {
          type: "string",
          enum: ["none", "urgent", "high", "medium", "low"],
          description: "How urgent it is. null clears it.",
        },
        lead: {
          ...PERSON,
          description: `Who leads it: me (the user), or a person. ${PERSON.description} nobody, none or null clears it.`,
        },
        members: {
          type: "string",
          description:
            "Every member, comma-separated, each as me (the user) or a name, alias or id from sona_person_list. Replaces the list; an empty string or null clears it.",
        },
        start: {
          type: "string",
          description:
            "The local day work starts: YYYY-MM-DD, today, tomorrow, or none or null to clear it.",
        },
        start_resolution: RESOLUTION,
        target: {
          type: "string",
          description: "The local day it should be done: YYYY-MM-DD, today, tomorrow, or none or null to clear it.",
        },
        target_resolution: RESOLUTION,
        hue: {
          type: "integer",
          minimum: 0,
          maximum: 360,
          description: "Its colour as degrees on the colour wheel.",
        },
        icon: {
          type: "string",
          description: "A short symbol or emoji. none or null clears it.",
        },
        labels: {
          type: "string",
          description:
            "Every label, by name or id from sona_work_labels, comma-separated. Replaces the list; an empty string or null clears it.",
        },
        links: {
          type: "array",
          items: { type: "string" },
          description:
            "Every link, each TITLE=URL or a bare URL. Replaces the list; an empty list or null clears it.",
        },
        patch: {
          type: "array",
          items: PROJECT_PATCH_STEP,
          minItems: 1,
          description:
            'Edits to details or summary in place, in order, applied after the fields above: [{"field":"description","op":"insert_after","anchor":"## Scope","value":"\\nAdds the export."}]. A step whose anchor is not there refuses the whole save.',
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["name"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "project-save",
      ...assigned("--project", text(input, "project")),
      ...nullable("--details", input, "details", ""),
      ...(input.summary === "" ? ["--summary=none"] : nullable("--summary", input, "summary", "none")),
      ...assigned("--status", text(input, "status")),
      ...nullable("--status-name", input, "status_name", "none"),
      ...nullable("--update-every", input, "update_every", "none"),
      ...assigned("--update-hour", count(input, "update_hour")),
      ...nullable("--priority", input, "priority", "none"),
      ...nullable("--lead", input, "lead", "none"),
      ...nullable("--members", input, "members", ""),
      ...nullable("--start", input, "start", "none"),
      ...nullable("--start-resolution", input, "start_resolution", "none"),
      ...nullable("--target", input, "target", "none"),
      ...nullable("--target-resolution", input, "target_resolution", "none"),
      ...assigned("--hue", count(input, "hue")),
      ...nullable("--icon", input, "icon", "none"),
      ...nullable("--labels", input, "labels", ""),
      ...links(input),
      ...objects("--patch-json", input, "patch", false),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "name", true),
    ],
  },
  {
    name: "sona_project_status_list",
    title: "List Sona project status names",
    description:
      "List the status names projects can take, each inside one of the six categories (backlog, planned, active, paused, completed, canceled), ordered by category then position. sona_project_save status_name sets one.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "project-statuses", "--json"],
  },
  {
    name: "sona_project_status_save",
    title: "Save a Sona project status name",
    description: `Make a project status name inside a category, or change one. With status, renames that one to name or moves it to category. Moving a name in use to another category moves those projects with it. Omitted descriptions and colors are kept. ${PLANNING_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        name: { type: "string", description: "The status name." },
        category: {
          type: "string",
          enum: ["backlog", "planned", "active", "paused", "completed", "canceled"],
          description: "The category it belongs to. Required when making a status.",
        },
        status: {
          type: "string",
          description: "The status name to change, from sona_project_status_list.",
        },
        description: {
          type: ["string", "null"],
          description: "A short description. Null or an empty string removes it.",
        },
        hue: {
          type: ["integer", "null"],
          minimum: 0,
          maximum: 360,
          description: "A color in degrees on the color wheel. Null uses the category's color.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["name"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "project-status-save",
      ...assigned("--category", text(input, "category")),
      ...assigned("--status", text(input, "status")),
      ...nullable("--description", input, "description", ""),
      ...assigned("--hue", input.hue === null ? "none" : count(input, "hue")),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "name", true),
    ],
  },
  {
    name: "sona_project_status_delete",
    title: "Delete a Sona project status name",
    description: `Delete a project status name. Projects using it keep its category and lose the name. ${PLANNING_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        name: {
          type: "string",
          description: "The status name, from sona_project_status_list.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["name"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "project-status-delete",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "name", true),
    ],
  },
  {
    name: "sona_project_delete",
    title: "Put a Sona project in the bin",
    description: `Put a project in the bin, or take it back out with restore:true. It leaves every list; its tasks stay, in no project. Thirty days later Sona deletes it for good with its milestones, links, labels and updates. sona_project_list trashed:true lists the bin. A project already that way is answered unchanged. ${PLANNING_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        project: PROJECT,
        restore: { type: "boolean", description: "Take the project back out of the bin." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["project"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "project-delete",
      ...(flag(input, "restore") ? ["--restore"] : []),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "project", true),
    ],
  },
  {
    name: "sona_project_update_list",
    title: "Read a Sona project's updates",
    description:
      "Read a project's posted updates, newest first: each one's id, health (on_track, at_risk or off_track), Markdown body, percent complete when it was posted, author (me or an agent by name), and when it was posted and edited. Pass next_cursor back as cursor for the next page.",
    inputSchema: {
      type: "object",
      properties: {
        project: PROJECT,
        limit: {
          type: "integer",
          minimum: 1,
          maximum: 100,
          description: "How many updates to return. Sona defaults to 20 and caps at 100.",
        },
        cursor: { type: "string", description: "next_cursor from the page before." },
      },
      required: ["project"],
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "project-updates",
      ...assigned("--limit", count(input, "limit")),
      ...assigned("--cursor", text(input, "cursor")),
      "--json",
      "--",
      text(input, "project", true),
    ],
  },
  {
    name: "sona_project_update_save",
    title: "Post a Sona project update",
    description: `Without id, post an update on project: its health and either a Markdown body or draft:true, which has Sona write it from what moved since the last update (tasks completed and started, milestones reached, the percent change) and the meetings linked to the project or its tasks since then, with the passage that names them; meetings kept on this Mac are never read. With dry_run:true it shows that draft without posting. With id, change the health or body of an update you posted; project and draft are then left out. ${PLANNING_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        project: PROJECT,
        id: {
          type: "string",
          description: "The update to change, by its id from sona_project_update_list.",
        },
        health: HEALTH,
        body: { type: "string", description: "The update, in Markdown." },
        draft: { type: "boolean", description: "Post the update Sona drafts instead of a body." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const id = text(input, "id");
      const body = assigned("--body", text(input, "body"));
      const tail = [
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        "--",
      ];
      if (id !== null) {
        if (text(input, "project") !== null || flag(input, "draft")) {
          throw new SonaInputError("With id, leave project and draft out.");
        }
        return [
          "work",
          "project-update-edit",
          ...assigned("--health", text(input, "health")),
          ...body,
          ...tail,
          id,
        ];
      }
      const project = text(input, "project", true);
      const health = text(input, "health", true);
      if (body.length > 0 === flag(input, "draft")) {
        throw new SonaInputError("Pass exactly one of body or draft:true.");
      }
      return ["work", "project-update", `--health=${health}`, ...body, ...tail, project];
    },
  },
  {
    name: "sona_project_update_delete",
    title: "Delete a Sona project update",
    description: `Delete an update you posted. No tool brings it back. dry_run:true shows the update without deleting it. ${PLANNING_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        id: {
          type: "string",
          description: "The update, by its id from sona_project_update_list.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "project-update-delete",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "id", true),
    ],
  },
  {
    name: "sona_project_archive",
    title: "Put a Sona project away",
    description: `Put a project away so it leaves the Projects page and sona_project_list, or bring it back with restore:true. Its tasks and milestones stay. A project already that way is answered unchanged. ${CATALOG_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        project: PROJECT,
        restore: { type: "boolean", description: "Bring a put-away project back." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["project"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "project-archive",
      ...(flag(input, "restore") ? ["--restore"] : []),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "project", true),
    ],
  },
  {
    name: "sona_milestone_list",
    title: "List a Sona project's milestones",
    description:
      "List one project's milestones in their order: each one's id, name, details, status, target day, open and done task counts, and revision.",
    inputSchema: {
      type: "object",
      properties: { project: PROJECT },
      required: ["project"],
      additionalProperties: false,
    },
    argv: (input) => ["work", "milestones", "--json", "--", text(input, "project", true)],
  },
  {
    name: "sona_milestone_get",
    title: "Read one Sona milestone",
    description:
      "Read one milestone of a project: its id, name, details, status, target day, open and done task counts, and revision.",
    inputSchema: {
      type: "object",
      properties: {
        project: PROJECT,
        milestone: {
          type: "string",
          description: "The milestone, by name or id from sona_milestone_list.",
        },
      },
      required: ["project", "milestone"],
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "milestone",
      "--json",
      "--",
      text(input, "project", true),
      text(input, "milestone", true),
    ],
  },
  {
    name: "sona_project_timeline",
    title: "Show Sona projects on a timeline",
    description:
      "List the projects whose days fall between from and to, earliest first, each with its status, start and target day, and the milestones with a target day in that span (id, name, status, target day, open and done task counts, revision). undated names the projects with neither a start nor a target day. cycles lists the cycles with a day in that span, as sona_cycle_list reads them. dependencies lists each project shown that waits on another shown, as sona_project_dependency_list reads them. Change a project's days with sona_project_save and a milestone's with sona_milestone_save.",
    inputSchema: {
      type: "object",
      properties: {
        from: {
          type: "string",
          description: "First day shown: YYYY-MM-DD, today or tomorrow. The first of this month when left out.",
        },
        to: {
          type: "string",
          description: "Last day shown. Three months from from when left out.",
        },
      },
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "timeline",
      ...assigned("--from", text(input, "from")),
      ...assigned("--to", text(input, "to")),
      "--json",
    ],
  },
  {
    name: "sona_work_insights",
    title: "Read lead time and triage time in Sona",
    description:
      "Read how long work takes over the last days: lead_time is created to done for each task done in the window, triage_time is time in triage until accepted or declined for each such decision in the window, each with count, median_ms and p90_ms (nearest rank, null when count is 0). accepted and declined count the triage decisions; weeks splits the window into weeks back from to, oldest first. The filters narrow the tasks as sona_work_list does; work from meetings kept on this Mac is left out.",
    inputSchema: {
      type: "object",
      properties: {
        days: {
          type: "integer",
          minimum: 1,
          maximum: 3650,
          description: "How many days back to read, ending now. Sona defaults to 30.",
        },
        side: WORK_SIDE,
        owner: { type: "string", description: "People by name or id, comma-separated; me or nobody." },
        project: { type: "string", description: "Projects by name or id, comma-separated; none for work in no project." },
        label: { type: "string", description: "Labels by name or id, comma-separated: work with any of them." },
        priority: { type: "string", description: "Comma-separated: urgent, high, medium, low or none." },
        cycle: { type: "string", description: "Only work planned in this cycle: current, next, its number, or none." },
      },
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "insights",
      ...assigned("--days", count(input, "days")),
      ...scopeFlags(input),
      "--json",
    ],
  },
  {
    name: "sona_milestone_reorder",
    title: "Order a Sona project's milestones",
    description: `Put a project's milestones in a new order. milestones names every one of them, by name or id from sona_milestone_list, first to last. ${PLANNING_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        project: PROJECT,
        milestones: {
          type: "array",
          items: { type: "string" },
          minItems: 1,
          description: "Every milestone of the project, first to last.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["project", "milestones"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "milestone-reorder",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "project", true),
      ...strings(input, "milestones"),
    ],
  },
  {
    name: "sona_milestone_save",
    title: "Save a Sona milestone",
    description: `Make a milestone in a project, or change one. Saving a name the project has no milestone by makes it; saving one it has changes that one; milestone renames another milestone to name. Fields left out stay as they are. ${CATALOG_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        project: PROJECT,
        name: { type: "string", description: "The milestone's name." },
        milestone: {
          type: "string",
          description: "The milestone to rename to name, by name or id from sona_milestone_list.",
        },
        target: {
          type: "string",
          description: "The local day it should be reached: YYYY-MM-DD, today, tomorrow, or none or null to clear it.",
        },
        details: {
          type: "string",
          description: "Plain-text details. An empty string or null clears them.",
        },
        status: {
          type: "string",
          enum: ["not-started", "in-progress", "done", "canceled"],
          description: "Where the milestone stands.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["project", "name"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "milestone-save",
      ...assigned("--milestone", text(input, "milestone")),
      ...nullable("--target", input, "target", "none"),
      ...nullable("--details", input, "details", ""),
      ...assigned("--status", text(input, "status")),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "project", true),
      text(input, "name", true),
    ],
  },
  {
    name: "sona_milestone_delete",
    title: "Delete a Sona milestone",
    description: `Delete a milestone. Its tasks stay in the project without it. ${CATALOG_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        project: PROJECT,
        milestone: {
          type: "string",
          description: "The milestone, by name or id from sona_milestone_list.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["project", "milestone"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "milestone-delete",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "project", true),
      text(input, "milestone", true),
    ],
  },
  {
    name: "sona_milestone_to_project",
    title: "Turn a Sona milestone into a project",
    description: `Make a project from a milestone: the new project takes the milestone's name, details and target day, and the parent project's priority, lead and members; the milestone's tasks move into it, and the milestone is deleted. Refused when a project already has that name. ${PLANNING_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        project: PROJECT,
        milestone: {
          type: "string",
          description: "The milestone, by name or id from sona_milestone_list.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["project", "milestone"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "milestone-to-project",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "project", true),
      text(input, "milestone", true),
    ],
  },
  {
    name: "sona_project_dependency_list",
    title: "List Sona project dependencies",
    description:
      "List the projects that wait on other projects, oldest first: each dependency's id, blocker and blocked (id and name), and broken, true when the blocker is still open and its target day, or start when it has none, falls after the day the blocked project starts, or its target when it has no start. project keeps the dependencies it is on either side of. Projects in the bin are left out.",
    inputSchema: {
      type: "object",
      properties: {
        project: { type: "string", description: "Only this project's dependencies, by name or id." },
      },
      additionalProperties: false,
    },
    argv: (input) => {
      const project = text(input, "project");
      return ["work", "project-dependencies", "--json", ...(project ? ["--", project] : [])];
    },
  },
  {
    name: "sona_project_relate",
    title: "Make a Sona project wait on another",
    description: `Make project wait on other (link blocked-by) or other wait on project (link blocking). The blocker should end before the project it blocks starts; the answer's broken says it does not. Relating two projects already related changes nothing and returns that dependency with already:true. Refused when the projects are the same or when the blocker already waits on the blocked project, directly or through others. ${PLANNING_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        project: PROJECT,
        link: { type: "string", enum: ["blocked-by", "blocking"], description: "Which way other points." },
        other: { type: "string", description: "The other project, by name or id from sona_project_list." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["project", "link", "other"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "project-relate",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "project", true),
      text(input, "link", true),
      text(input, "other", true),
    ],
  },
  {
    name: "sona_project_unrelate",
    title: "Take a Sona project dependency off",
    description: `Take off the dependency named as sona_project_relate made it: project blocked-by other, or project blocking other. ${PLANNING_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        project: PROJECT,
        link: { type: "string", enum: ["blocked-by", "blocking"], description: "Which way other points." },
        other: { type: "string", description: "The other project, by name or id from sona_project_list." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["project", "link", "other"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "project-unrelate",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "project", true),
      text(input, "link", true),
      text(input, "other", true),
    ],
  },
  {
    name: "sona_initiative_list",
    title: "List Sona initiatives",
    description:
      "List the initiatives, goals one level above projects, by name: each one's id, name, details, status (backlog, planned, active, paused, completed or canceled), priority, labels (names), owner (me or a person), target day, parent (the initiative it sits under), children (the initiatives under it), projects (id and name), progress (projects, completed_projects, open_tasks, done_tasks, percent of tasks done) and latest_update (health, body, progress, author). Archived projects and projects in the bin are left out of projects and progress.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "initiative-list", "--json"],
  },
  {
    name: "sona_initiative_get",
    title: "Read a Sona initiative",
    description:
      "Read one initiative as sona_initiative_list does, with each of its projects as sona_project_list reads them: status, lead, target day, open and done tasks.",
    inputSchema: {
      type: "object",
      properties: { initiative: INITIATIVE },
      required: ["initiative"],
      additionalProperties: false,
    },
    argv: (input) => ["work", "initiative-show", "--json", "--", text(input, "initiative", true)],
  },
  {
    name: "sona_initiative_new",
    title: "Make a Sona initiative",
    description: `Make an initiative called name. Names are unique ignoring case. ${PLANNING_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        name: { type: "string", description: "The initiative's name." },
        ...INITIATIVE_FIELDS,
      },
      required: ["name"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "initiative-new",
      ...initiativeFlags(input, agent),
      "--",
      text(input, "name", true),
    ],
  },
  {
    name: "sona_initiative_update",
    title: "Change a Sona initiative",
    description: `Change an initiative's name, details, owner, target day, status, parent, priority or labels. Fields left out stay as they are; null clears one. A call that changes nothing answers with action unchanged and operation_id null. ${PLANNING_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        initiative: INITIATIVE,
        name: { type: "string", description: "A new name." },
        ...INITIATIVE_FIELDS,
      },
      required: ["initiative"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "initiative-update",
      ...assigned("--name", text(input, "name")),
      ...initiativeFlags(input, agent),
      "--",
      text(input, "initiative", true),
    ],
  },
  {
    name: "sona_initiative_delete",
    title: "Delete a Sona initiative",
    description: `Delete an initiative for good. Its projects stay, in no initiative. ${PLANNING_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        initiative: INITIATIVE,
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["initiative"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "initiative-delete",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "initiative", true),
    ],
  },
  {
    name: "sona_initiative_add_project",
    title: "Put a Sona project in an initiative",
    description: `Put a project in an initiative. A project sits in one initiative at most, so this moves it out of any other. ${PLANNING_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        initiative: INITIATIVE,
        project: PROJECT,
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["initiative", "project"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "initiative-add-project",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "initiative", true),
      text(input, "project", true),
    ],
  },
  {
    name: "sona_initiative_remove_project",
    title: "Take a Sona project out of its initiative",
    description: `Take a project out of the initiative it is in. Refused when the project is not in that initiative. ${PLANNING_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        initiative: INITIATIVE,
        project: PROJECT,
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["initiative", "project"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "initiative-remove-project",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "initiative", true),
      text(input, "project", true),
    ],
  },
  {
    name: "sona_initiative_update_list",
    title: "Read a Sona initiative's updates",
    description:
      "Read an initiative's posted updates, newest first: each one's id, health (on_track, at_risk or off_track), Markdown body, percent of its projects' tasks done when it was posted, author (me or an agent by name), and when it was posted and edited. Pass next_cursor back as cursor for the next page.",
    inputSchema: {
      type: "object",
      properties: {
        initiative: INITIATIVE,
        limit: {
          type: "integer",
          minimum: 1,
          maximum: 100,
          description: "How many updates to return. Sona defaults to 20 and caps at 100.",
        },
        cursor: { type: "string", description: "next_cursor from the page before." },
      },
      required: ["initiative"],
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "initiative-update-list",
      ...assigned("--limit", count(input, "limit")),
      ...assigned("--cursor", text(input, "cursor")),
      "--json",
      "--",
      text(input, "initiative", true),
    ],
  },
  {
    name: "sona_initiative_update_save",
    title: "Post a Sona initiative update",
    description: `Without id, post an update on initiative: its health and a Markdown body on how it is going. With id, change the health or body of an update you posted; initiative is then left out. ${PLANNING_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        initiative: INITIATIVE,
        id: {
          type: "string",
          description: "The update to change, by its id from sona_initiative_update_list.",
        },
        health: { ...HEALTH, description: "How the initiative is going." },
        body: { type: "string", description: "The update, in Markdown." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const id = text(input, "id");
      const tail = [
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        "--",
      ];
      if (id !== null) {
        if (text(input, "initiative") !== null) {
          throw new SonaInputError("With id, leave initiative out.");
        }
        return [
          "work",
          "initiative-update-edit",
          ...assigned("--health", text(input, "health")),
          ...assigned("--body", text(input, "body")),
          ...tail,
          id,
        ];
      }
      const initiative = text(input, "initiative", true);
      const health = text(input, "health", true);
      const body = text(input, "body", true);
      return [
        "work",
        "initiative-update-post",
        `--health=${health}`,
        `--body=${body}`,
        ...tail,
        initiative,
      ];
    },
  },
  {
    name: "sona_initiative_update_delete",
    title: "Delete a Sona initiative update",
    description: `Delete an initiative update you posted. No tool brings it back. dry_run:true shows the update without deleting it. ${PLANNING_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        id: {
          type: "string",
          description: "The update, by its id from sona_initiative_update_list.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "initiative-update-delete",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "id", true),
    ],
  },
  {
    name: "sona_project_template_list",
    title: "List Sona project templates",
    description:
      "List project templates by name: each one's id, details, lead, members, milestones (name, details, offset_days after the project's start, none when it has no target day), tasks (title, details, label names, priority, estimate, milestone name, parent: the place in tasks of the task it sits under) and revision. A task drawn from a meeting kept on this Mac is left out.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "project-template-list", "--json"],
  },
  {
    name: "sona_project_template_save",
    title: "Save a Sona project as a template",
    description: `Save a project as a template: its description, lead and members, its milestones as days after its start day (or the day it was made when it has no start), and its tasks with their details, priorities, labels, estimates and milestones. Tasks waiting in triage, canceled, duplicate and binned are left out, and so is work drawn from a meeting kept on this Mac; sub-tasks are kept as tasks of their own. Saving under a name a template already has refills that template. ${PLANNING_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        name: { type: "string", description: "The template's name." },
        project: PROJECT,
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["name", "project"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "project-template-save",
      ...assigned("--project", text(input, "project", true)),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "name", true),
    ],
  },
  {
    name: "sona_project_template_delete",
    title: "Delete a Sona project template",
    description: `Delete a project template. Projects made from it stay. ${PLANNING_WRITES}`,
    mutates: "destroys",
    inputSchema: {
      type: "object",
      properties: {
        template: { type: "string", description: "The template's name or id from sona_project_template_list." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["template"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "project-template-delete",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "template", true),
    ],
  },
  {
    name: "sona_project_new",
    title: "Make a Sona project from a template",
    description: `Make a project called name from a template, starting on start: the template's description, lead and members, each milestone due its offset_days after start, and each task, not started and owned by nobody, in its milestone with its priority, labels and estimate. A task drawn from a meeting since kept on this Mac is left out. A lead or member since merged into another person comes as that person; one since deleted is left off, and so are labels since deleted, retired or kept to projects. A name another project has is refused, except on a retry with the same operation_id. ${PLANNING_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        name: { type: "string", description: "The new project's name." },
        template: { type: "string", description: "The template's name or id from sona_project_template_list." },
        start: {
          type: "string",
          description: "The project's start day: YYYY-MM-DD, today or tomorrow. Today when left out.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["name", "template"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "project-new",
      ...assigned("--template", text(input, "template", true)),
      ...assigned("--start", text(input, "start")),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "name", true),
    ],
  },
  {
    name: "sona_work_import",
    title: "Import into Sona from another tracker",
    description: `Import tasks from another tracker's export files on this Mac: Linear (its issues, projects or initiatives CSV, or a saved API answer as .json with issues, comments, projects, milestones, cycles, initiatives, labels, documents and views), a CSV sheet (Sona's columns from sona_work_import_template, its usual synonyms, or map), Jira's or Asana's or Shortcut's CSV, GitHub issues JSON (gh issue list --json), or a Trello board's JSON. Tasks keep their status, priority, estimate, due day, labels, project, milestone, parent and dates; Linear cycles still running land in Sona's cycle covering the same days; comments keep their authors; documents become notes; views whose filters Sona can hold become saved views. A project, label or initiative with a name Sona already has is used as it is. Open work untouched for six months and finished work land archived. A second import skips what the first brought in unless update_existing. Each new task gets the Migrated label unless label says otherwise. Call with dry_run:true first: the answer counts what was read as active, stale and completed and lists what each record would become. The answer's id undoes it with sona_work_import_revert. ${PLANNING_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        from: {
          type: "string",
          enum: ["linear", "csv", "jira", "github", "asana", "shortcut", "trello"],
          description: "The tracker the files come from.",
        },
        files: {
          type: "array",
          items: { type: "string" },
          description: "Absolute paths of the export files, read together as one import.",
        },
        map: {
          type: "array",
          items: { type: "string" },
          description:
            "For from:csv, which column fills which field, each as FIELD=COLUMN such as \"title=Summary\". Fields: id, title, details, status, priority, owner, labels, estimate, due, created, completed, project, parent, url. Fields left out are found by their usual headers.",
        },
        copy: {
          type: "array",
          items: { type: "string" },
          description:
            "What to copy beside the tasks, any of labels, projects, milestones, cycles, initiatives, comments, documents, views. Everything when left out.",
        },
        include: {
          type: "array",
          items: { type: "string" },
          description:
            "Which tasks, any of active (open, touched in six months), stale (open, older), completed, all. All when left out.",
        },
        label: {
          type: "string",
          description: "The label every new task gets; \"none\" for no label. Migrated when left out.",
        },
        keep_numbers: {
          type: "boolean",
          description: "Give each task the number it had there (ENG-12 becomes S-12). Refused unless Sona has no tasks.",
        },
        update_existing: {
          type: "boolean",
          description: "Refresh tasks an earlier import brought in instead of skipping them.",
        },
        me: {
          type: "array",
          items: { type: "string" },
          description: "Names the user goes by there: tasks assigned to them become theirs and their comments stay theirs.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["from", "files"],
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const pairs = input.map === undefined || input.map === null ? [] : strings(input, "map");
      const map: Record<string, string> = {};
      for (const pair of pairs) {
        const split = pair.indexOf("=");
        if (split <= 0) throw new SonaInputError("map entries are FIELD=COLUMN, such as title=Summary.");
        map[pair.slice(0, split).trim()] = pair.slice(split + 1).trim();
      }
      const me = input.me === undefined || input.me === null ? [] : strings(input, "me");
      return [
        "work",
        "import",
        ...assigned("--from", text(input, "from", true)),
        ...(pairs.length === 0 ? [] : [`--map=${JSON.stringify(map)}`]),
        ...joined("--copy", input, "copy"),
        ...joined("--include", input, "include"),
        ...assigned("--label", text(input, "label")),
        ...(flag(input, "keep_numbers") ? ["--keep-numbers"] : []),
        ...(flag(input, "update_existing") ? ["--update-existing"] : []),
        ...me.map((name) => `--me=${name}`),
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        "--",
        ...strings(input, "files"),
      ];
    },
  },
  listing(
    "sona_work_imports",
    "imports",
    "List imports into Sona",
    "List every import from another tracker, newest first: its id, source, file names, when it ran, whether it was undone, and how many tasks, projects, milestones, labels, initiatives, comments, notes and views it made, archived, matched or skipped.",
  ),
  {
    name: "sona_work_import_revert",
    title: "Undo an import into Sona",
    description: `Undo an import: its tasks and projects go to the bin, where they can be restored for 30 days; milestones it added to existing projects, labels no other task carries, initiatives, saved views and notes nobody changed since are removed. An import already undone changes nothing. ${PLANNING_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        import: { type: "string", description: "The import's id, from sona_work_imports or sona_work_import." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["import"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "import-revert",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "import", true),
    ],
  },
  listing(
    "sona_work_import_template",
    "import-template",
    "Get Sona's CSV import template",
    "Return Sona's CSV import template: the header row sona_work_import reads with from:csv (ID, Title, Details, Status, Priority, Owner, Labels, Estimate, Due, Created, Completed, Project, Parent, Link) and one example row.",
  ),
  {
    name: "sona_person_list",
    title: "List people in Sona",
    description:
      "List the people the People page shows, by name: each one's id, the other names they go by, role, organization, emails, notes, open tasks they owe, meeting count and last meeting. query keeps people whose name or any alias contains it. Every tool that takes a person matches the name or any alias.",
    inputSchema: {
      type: "object",
      properties: {
        query: {
          type: "string",
          description: "Only people whose name or alias contains this.",
        },
      },
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "people",
      ...assigned("--query", text(input, "query")),
      "--json",
    ],
  },
  {
    name: "sona_person_save",
    title: "Save a person in Sona",
    description: `Add a person, or change one. Saving a name nobody goes by adds them; saving a name or alias one person goes by changes that person; person renames another person to name and keeps the old name as an alias. A name or alias that already belongs to someone else is refused: merge the two with sona_person_merge. Fields left out stay as they are. ${CATALOG_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        name: { type: "string", description: "The person's name." },
        person: {
          ...PERSON,
          description: `The person to rename to name. ${PERSON.description}`,
        },
        aliases: {
          type: "string",
          description:
            "Every other name they go by, comma-separated. Replaces the list; an empty string or null clears it.",
        },
        role: { type: "string", description: "Their role. An empty string or null clears it." },
        org: {
          type: "string",
          description: "Their organization. An empty string or null clears it.",
        },
        email: {
          type: "string",
          description:
            "Their email addresses, comma-separated. Replaces the list; an empty string or null clears it.",
        },
        notes: { type: "string", description: "Notes about them. An empty string or null clears them." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["name"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "person-save",
      ...assigned("--person", text(input, "person")),
      ...nullable("--aliases", input, "aliases", ""),
      ...nullable("--role", input, "role", ""),
      ...nullable("--org", input, "org", ""),
      ...nullable("--email", input, "email", ""),
      ...nullable("--notes", input, "notes", ""),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "name", true),
    ],
  },
  {
    name: "sona_person_merge",
    title: "Merge two people in Sona",
    description: `Fold one person into another: their tasks, meeting quotes and speaker links move to into, and person is gone. When both have a saved voice, voice says which one stays: into keeps into's voice, from keeps person's, both combines them; without it Sona refuses. Every choice but both deletes one saved voice for good. dry_run shows the person as the merge would leave them, and whether a voice choice is needed, without changing anything. ${CATALOG_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        person: { ...PERSON, description: `The person to fold away. ${PERSON.description}` },
        into: { ...PERSON, description: `The person who keeps everything. ${PERSON.description}` },
        voice: {
          type: "string",
          enum: ["into", "from", "both"],
          description: "When both people have a saved voice: into keeps into's, from keeps person's, both combines them.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["person", "into"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "person-merge",
      `--into=${text(input, "into", true)}`,
      ...assigned("--voice", text(input, "voice")),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "person", true),
    ],
  },
  {
    name: "sona_person_get",
    title: "Read one person's page in Sona",
    description:
      "Read one person's page in one call: their summary, role, organization, emails and notes, the meetings they are linked to (confirmed or suggested), their open commitments, the documents filed under them, the projects they lead or are a member of (lead:true for lead, archived:true when archived), and their contact card. Meetings kept on this Mac are left out, and so is the summary when one of them fed it (summary_left_out:true).",
    inputSchema: {
      type: "object",
      properties: { person: PERSON },
      required: ["person"],
      additionalProperties: false,
    },
    argv: (input) => ["work", "person", "--json", "--", text(input, "person", true)],
  },
  {
    name: "sona_company_list",
    title: "List companies in Sona",
    description: "List the companies Sona knows from the organizations people carry, with how many people and meetings each has.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "companies", "--json"],
  },
  {
    name: "sona_company_get",
    title: "Read one company in Sona",
    description: "Read one company: its people, its meetings and its open commitments. Meetings kept on this Mac are left out.",
    inputSchema: {
      type: "object",
      properties: { company: { type: "string", description: "The company's name, as sona_company_list shows it." } },
      required: ["company"],
      additionalProperties: false,
    },
    argv: (input) => ["work", "company", "--json", "--", text(input, "company", true)],
  },
  {
    name: "sona_person_first_met",
    title: "Read when you first met someone in Sona",
    description:
      "Read when the user first met a person, in which meeting, and who Sona thinks introduced them, with the suggestion still waiting for an answer. Left out when the first meeting is kept on this Mac (left_out:true).",
    inputSchema: {
      type: "object",
      properties: { person: PERSON },
      required: ["person"],
      additionalProperties: false,
    },
    argv: (input) => ["work", "first-met", "--json", "--", text(input, "person", true)],
  },
  {
    name: "sona_person_first_met_answer",
    title: "Answer who introduced you to someone in Sona",
    description: `Answer who introduced the user to a person, as the person page's first-met card does: yes takes the introducer Sona heard, no turns it down. ${PEOPLE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        person: PERSON,
        answer: { type: "string", enum: ["yes", "no"], description: "Take (yes) or turn down (no) the introduction." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["person", "answer"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "first-met-answer",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "person", true),
      text(input, "answer", true),
    ],
  },
  {
    name: "sona_person_link",
    title: "Link a person to a Sona meeting",
    description: `Link a person to a meeting, confirm a link Sona suggested with confirm:true, or take them off the meeting with remove:true, as the person page's meeting list does. ${PEOPLE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        person: PERSON,
        meeting_id: MEETING_ID,
        confirm: { type: "boolean", description: "Confirm the link Sona suggested." },
        remove: { type: "boolean", description: "Take the person off the meeting." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["person", "meeting_id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "person-link",
      ...(flag(input, "confirm") ? ["--confirm"] : []),
      ...(flag(input, "remove") ? ["--remove"] : []),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "person", true),
      text(input, "meeting_id", true),
    ],
  },
  {
    name: "sona_person_split",
    title: "Split a person in Sona",
    description: `Move some of a person's meetings, other names, emails or documents to another person (into) or a new one (new_person), as the person page's split sheet does. Give at least one of meetings, aliases, emails, documents. ${PEOPLE_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        person: PERSON,
        into: { ...PERSON, description: `The person who takes what moves. ${PERSON.description}` },
        new_person: { type: "string", description: "Add a person with this name to take what moves." },
        meetings: { type: "string", description: "Meeting ids to move, comma-separated." },
        aliases: { type: "string", description: "Other names to move, comma-separated." },
        emails: { type: "string", description: "Emails to move, comma-separated." },
        documents: { type: "string", description: "Document ids to move, comma-separated." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["person"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "person-split",
      ...assigned("--into", text(input, "into")),
      ...assigned("--new", text(input, "new_person")),
      ...assigned("--meetings", text(input, "meetings")),
      ...assigned("--aliases", text(input, "aliases")),
      ...assigned("--emails", text(input, "emails")),
      ...assigned("--documents", text(input, "documents")),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "person", true),
    ],
  },
  {
    name: "sona_person_delete",
    title: "Delete a person from Sona",
    description: `Delete a person with their meeting links and saved voice, which no tool brings back. ${PEOPLE_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: { person: PERSON, dry_run: DRY_RUN, operation_id: OPERATION_ID },
      required: ["person"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "person-delete",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "person", true),
    ],
  },
  {
    name: "sona_person_photo",
    title: "Set or remove a person's photo in Sona",
    description: `Set a person's photo from a PNG or JPEG file on this Mac (file), cropped to a square, or take it off with remove:true, which deletes the photo for good. ${PEOPLE_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        person: PERSON,
        file: { type: "string", description: "The absolute path of a PNG or JPEG on this Mac, at most 10 MB." },
        remove: { type: "boolean", description: "Take the photo off." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["person"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "person-photo",
      ...assigned("--file", text(input, "file")),
      ...(flag(input, "remove") ? ["--remove"] : []),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "person", true),
    ],
  },
  {
    name: "sona_person_contact_remove",
    title: "Take the contact card off a person in Sona",
    description: `Take the contact card off a person, as the person page's remove contact does. ${PEOPLE_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: { person: PERSON, dry_run: DRY_RUN, operation_id: OPERATION_ID },
      required: ["person"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "person-contact-remove",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "person", true),
    ],
  },
  {
    name: "sona_meeting_list",
    title: "List Sona meetings with who was in them",
    description:
      "List meetings, newest first: each one's id, title, start, minutes, whether it was processed, and the people in it. Read has_more before treating the list as complete; to see older meetings, raise limit, or narrow with since. title, status and folder narrow it the way the meetings list's search box, status filter and folder chips do.",
    inputSchema: {
      type: "object",
      properties: {
        since: {
          type: "string",
          description: "Only meetings from then on: a local day as YYYY-MM-DD, or milliseconds since the epoch.",
        },
        limit: LIMIT,
        title: { type: "string", description: "Only meetings whose title contains this, ignoring case." },
        status: {
          type: "string",
          enum: ["ready", "processing", "failed"],
          description: "Only meetings whose notes are ready, still being written, or failed.",
        },
        folder: { type: "string", description: "Only meetings filed in this folder, by name or id from sona_meeting_folders." },
      },
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "meetings",
      ...assigned("--since", text(input, "since")),
      ...assigned("--limit", count(input, "limit")),
      ...assigned("--title", text(input, "title")),
      ...assigned("--status", text(input, "status")),
      ...assigned("--folder", text(input, "folder")),
      "--json",
    ],
  },
  {
    name: "sona_meeting_get",
    title: "Read a Sona meeting with its commitments",
    description:
      "Read one meeting: its summary, the commitments it left with who owes them, the folders it is in, its speakers under meeting_speakers with the speaker_id sona_speaker_assign takes and needs_name for the ones nobody has named, and with transcript:true every line with who said it.",
    inputSchema: {
      type: "object",
      properties: {
        meeting_id: MEETING_ID,
        transcript: { type: "boolean", description: "Include the transcript with speaker turns." },
      },
      required: ["meeting_id"],
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "meeting",
      ...(flag(input, "transcript") ? ["--transcript"] : []),
      "--json",
      "--",
      text(input, "meeting_id", true),
    ],
  },
  {
    name: "sona_work_delegate",
    title: "Hand a Sona task to an agent",
    description: `Hand one task to a named agent so the app shows who is working it, or take it back with to:"none". The answer carries the prompt to paste into that agent. Handing it to the agent already on it changes nothing and answers replayed:true. ${ORGANIZE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        task: TASK,
        to: {
          type: "string",
          description: 'The agent, as Sona shows it: "Claude Code", "Codex"; none takes the task back.',
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["task", "to"],
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const to = text(input, "to", true);
      return [
        "work",
        "delegate",
        to.trim().toLowerCase() === "none" ? "--take-back" : `--to=${to}`,
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        "--",
        text(input, "task", true),
      ];
    },
  },
  {
    name: "sona_work_day",
    title: "Read a day's focus in Sona",
    description:
      "Read the up to three tasks picked as a day's focus, in order, and when they were picked.",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: { day: DAY },
      additionalProperties: false,
    },
    argv: (input) => ["work", "day", "--json", "--", text(input, "day") ?? "today"],
  },
  {
    name: "sona_work_day_plan",
    title: "Pick a day's focus in Sona",
    description: `Pick up to three tasks as a day's focus, in order. They replace the day's earlier picks; tasks:"none" empties it. Picking what is already picked answers replayed:true. ${ORGANIZE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        tasks: { ...TASKS, description: `${TASKS.description} At most three, in order; none empties the day.` },
        day: DAY,
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["tasks"],
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const picked = tasks(input, "tasks");
      const clear = picked.length === 1 && picked[0]?.toLowerCase() === "none";
      return [
        "work",
        "focus",
        ...assigned("--day", text(input, "day")),
        ...(clear ? ["--clear"] : []),
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        ...(clear ? [] : ["--", ...picked]),
      ];
    },
  },
  {
    name: "sona_work_keep",
    title: "Keep stale Sona tasks as they are",
    description: `Keep open tasks nobody has touched for 30 days as they are: they leave the stale list (sona_work_list with stale:true) without another change. ${ORGANIZE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: { tasks: TASKS, dry_run: DRY_RUN, operation_id: OPERATION_ID },
      required: ["tasks"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "keep",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      ...tasks(input, "tasks"),
    ],
  },
  {
    name: "sona_work_brief",
    title: "Brief before talking to someone",
    description:
      "One screen before talking to a person: the open work the user owes them and they owe the user (task handles), the talking points saved for them with their ids, and what was decided the last time they met.",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: { person: PERSON },
      required: ["person"],
      additionalProperties: false,
    },
    argv: (input) => ["work", "brief", "--json", "--", text(input, "person", true)],
  },
  {
    name: "sona_work_talking_point_add",
    title: "Add a Sona talking point",
    description: `Save something to raise the next time the user talks to a person; it shows in their brief. The same text for the same person on the same day lands once. ${ORGANIZE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        person: PERSON,
        text: { type: "string", description: "What to raise, up to 500 characters." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["person", "text"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "talking-point",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "person", true),
      text(input, "text", true),
    ],
  },
  {
    name: "sona_work_talking_point_done",
    title: "Mark a Sona talking point done",
    description: `Mark a talking point done, or not done with undo:true. A point already that way answers replayed:true. ${ORGANIZE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        id: { type: "string", description: "The talking point's id, from sona_work_brief." },
        undo: { type: "boolean", description: "Mark it not done again." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "talking-point-done",
      ...(flag(input, "undo") ? ["--undo"] : []),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "id", true),
    ],
  },
  {
    name: "sona_meeting_loop_reopen",
    title: "Reopen a Sona meeting loop",
    description: `Reopen a meeting loop that was resolved or set aside; a task tracking it reopens with it. A loop already open answers replayed:true. ${LOOP_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: { loop_id: LOOP_ID, dry_run: DRY_RUN, operation_id: OPERATION_ID },
      required: ["loop_id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "loop-reopen",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "loop_id", true),
    ],
  },
  {
    name: "sona_meeting_loop_assign",
    title: "Set a Sona meeting loop's owner",
    description: `Set who owns a meeting loop, or owner:"none" to clear it. The same owner again answers replayed:true. ${LOOP_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        loop_id: LOOP_ID,
        owner: { ...PERSON, description: `${PERSON.description} none clears the owner.` },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["loop_id", "owner"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "loop-owner",
      `--owner=${text(input, "owner", true)}`,
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "loop_id", true),
    ],
  },
  {
    name: "sona_speaker_assign",
    title: "Say who a speaker in a Sona meeting is",
    description: `Say who one of a meeting's speakers is, as the speaker menu in the transcript does: person names someone already in Sona, new_person adds a person with that name, and undo:true marks the speaker unknown the way Mark as unknown does. Give exactly one of the three. speaker is the name the transcript shows ("Speaker 2") or a speaker_id from sona_meeting_get. Changing who a named speaker is, or undo, deletes the voice samples Sona kept from that speaker, which no tool brings back. Sona never remembers the voice from this call: saving a voice profile stays a step the user takes in the app. A meeting kept on this Mac answers not_found. A speaker that already reads that way answers replayed:true. It needs Settings > Agents > External access and External mutations, and Agents' changes set to Apply: with access or mutations off Sona refuses with consent_required, and while agents' changes wait for the user it refuses with invalid_request naming the setting. dry_run:true shows the result without writing. Repeating an operation_id answers the first result again. The meeting's history names the user, not the agent, as the one who named the speaker.`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        meeting_id: MEETING_ID,
        speaker: {
          type: "string",
          description: 'The speaker as the transcript names them, such as "Speaker 2", or their speaker_id from sona_meeting_get.',
        },
        person: PERSON,
        new_person: { type: "string", description: "Add a person with this name and say the speaker is them." },
        undo: { type: "boolean", description: "Mark the speaker unknown again." },
        same_voice: {
          type: "boolean",
          description:
            "Name the same voice too in the other meetings Sona heard it in where nobody named it (see sona_speaker_voices). Meetings kept on this Mac are left alone.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["meeting_id", "speaker"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "speaker-assign",
      ...assigned("--person", text(input, "person")),
      ...assigned("--new", text(input, "new_person")),
      ...(flag(input, "undo") ? ["--undo"] : []),
      ...(flag(input, "same_voice") ? ["--same-voice"] : []),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "meeting_id", true),
      text(input, "speaker", true),
    ],
  },
  {
    name: "sona_speaker_voices",
    title: "Read what voice matching says about a Sona meeting",
    description:
      "Read what voice matching says about a meeting's speakers: the person it suggests for each waiting speaker, the other meetings it heard each unnamed voice in (meetings kept on this Mac left out), and the speakers it named by itself with the name each had before.",
    inputSchema: {
      type: "object",
      properties: { meeting_id: MEETING_ID },
      required: ["meeting_id"],
      additionalProperties: false,
    },
    argv: (input) => ["work", "speaker-voices", "--json", "--", text(input, "meeting_id", true)],
  },
  {
    name: "sona_speaker_confirm",
    title: "Take voice matching's suggestion for a speaker",
    description: `Take the person voice matching suggests for a waiting speaker, as the suggestion button in the transcript does; for the user's own voice it names the speaker with the user's name. speaker is the name the transcript shows or a speaker_id from sona_speaker_voices. A meeting kept on this Mac answers not_found. ${ORGANIZE_WRITES} The meeting's history names the user.`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        meeting_id: MEETING_ID,
        speaker: { type: "string", description: "The speaker as the transcript names them, or their speaker_id." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["meeting_id", "speaker"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "speaker-confirm",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "meeting_id", true),
      text(input, "speaker", true),
    ],
  },
  {
    name: "sona_speaker_voice_undo",
    title: "Undo a name voice matching gave a speaker",
    description: `Give a speaker that voice matching named by itself back the name it had, as the transcript's undo does. A meeting kept on this Mac answers not_found. ${ORGANIZE_WRITES} The meeting's history names the user.`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        meeting_id: MEETING_ID,
        speaker: { type: "string", description: "The speaker as the transcript names them, or their speaker_id." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["meeting_id", "speaker"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "speaker-voice-undo",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "meeting_id", true),
      text(input, "speaker", true),
    ],
  },
  ...meetingLibraryTools(),
  {
    name: "sona_planning_track_action",
    title: "Track a meeting action as a Sona task",
    description: `Make a task in a project from an action a meeting left with no task; the answer lists the task. ${ORGANIZE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        loop_id: LOOP_ID,
        project: PROJECT,
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["loop_id", "project"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "action-track",
      `--project=${text(input, "project", true)}`,
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "loop_id", true),
    ],
  },
  actionAside("dismiss", "Set a meeting action aside", "Set an action a meeting left with no task aside as not work, so planning stops asking about it."),
  actionAside("restore", "Ask about a meeting action again", "Bring back an action set aside as not work, so planning asks about it again."),
  {
    name: "sona_scratchpad_create",
    title: "Make a Sona note",
    description: `Make a note; its first words become its title. Name one of task, project or cycle to file the note as a document of it; the answer's document_of says which. ${NOTE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        body: { type: "string", description: "The note's text." },
        task: { type: "string", description: "A task the note is about: S-12, 12 or its id." },
        project: { type: "string", description: "A project the note is about, by name or id." },
        cycle: { type: "string", description: "A cycle the note is about: current, next, or its number." },
        dry_run: DRY_RUN,
        operation_id: { ...OPERATION_ID, description: NOTE_OPERATION },
      },
      required: ["body"],
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const about = (["task", "project", "cycle"] as const).flatMap((key) => {
        const value = text(input, key);
        return value === null ? [] : [`--${key}=${value}`];
      });
      return [
        "work",
        "note-new",
        ...about,
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        "--",
        text(input, "body", true),
      ];
    },
  },
  {
    name: "sona_scratchpad_update_body",
    title: "Change a Sona note",
    description: `Replace a note's whole body; the old body stays as a version the user can put back. The same body again answers replayed:true. ${NOTE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        note_id: NOTE_ID,
        body: { type: "string", description: "The whole new body." },
        dry_run: DRY_RUN,
        operation_id: { ...OPERATION_ID, description: NOTE_OPERATION },
      },
      required: ["note_id", "body"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "note-edit",
      `--body=${text(input, "body") ?? ""}`,
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "note_id", true),
    ],
  },
  {
    name: "sona_scratchpad_set_pinned",
    title: "Pin a Sona note",
    description: `Pin a note, or unpin it with pinned:false. A note already that way answers replayed:true. ${NOTE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        note_id: NOTE_ID,
        pinned: { type: "boolean", description: "true pins, false unpins." },
        dry_run: DRY_RUN,
        operation_id: { ...OPERATION_ID, description: NOTE_OPERATION },
      },
      required: ["note_id", "pinned"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "note-pin",
      ...(flag(input, "pinned") ? [] : ["--unpin"]),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "note_id", true),
    ],
  },
  {
    name: "sona_scratchpad_link",
    title: "Link to a Sona note",
    description: `Link a meeting, a person or another note to a note, as the note's sources, or file the note under a cycle with kind:"cycle". A link already there answers replayed:true. To make a note a document of a task or project, use sona_planning_link_source with source_kind:"note". ${NOTE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        note_id: NOTE_ID,
        kind: {
          type: "string",
          enum: ["meeting", "person", "note", "cycle"],
          description: "What to link: a meeting, a person, another note, or a cycle the note is about.",
        },
        source_id: {
          type: "string",
          description:
            "Its id: a meeting's uuid from sona_meeting_list, a person's uuid from sona_person_list, another note's id, or a cycle: current, next, or its number.",
        },
        dry_run: DRY_RUN,
        operation_id: { ...OPERATION_ID, description: NOTE_OPERATION },
      },
      required: ["note_id", "kind", "source_id"],
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const kind = text(input, "kind", true);
      if (kind !== "meeting" && kind !== "person" && kind !== "note" && kind !== "cycle") {
        throw new SonaInputError("kind must be meeting, person, note or cycle.");
      }
      return [
        "work",
        "note-link",
        `--${kind}=${text(input, "source_id", true)}`,
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        "--",
        text(input, "note_id", true),
      ];
    },
  },
  {
    name: "sona_scratchpad_unlink",
    title: "Unlink a source from a Sona note",
    description: `Take a linked meeting, person or note off a note's sources, or take the note off a cycle with kind:"cycle". A source not linked answers replayed:true. ${NOTE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        note_id: NOTE_ID,
        kind: {
          type: "string",
          enum: ["meeting", "person", "note", "cycle"],
          description: "What to unlink: a meeting, a person, another note, or a cycle.",
        },
        source_id: { type: "string", description: "Its id, as the note's sources list it." },
        dry_run: DRY_RUN,
        operation_id: { ...OPERATION_ID, description: NOTE_OPERATION },
      },
      required: ["note_id", "kind", "source_id"],
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const kind = text(input, "kind", true);
      if (kind !== "meeting" && kind !== "person" && kind !== "note" && kind !== "cycle") {
        throw new SonaInputError("kind must be meeting, person, note or cycle.");
      }
      return [
        "work",
        "note-unlink",
        `--${kind}=${text(input, "source_id", true)}`,
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        "--",
        text(input, "note_id", true),
      ];
    },
  },
  {
    name: "sona_scratchpad_delete",
    title: "Delete a Sona note",
    description: `Delete a note and every saved version of it, and take it off the meetings it was linked to. It cannot be undone. Repeating the call answers replayed:true. ${NOTE_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: { note_id: NOTE_ID, dry_run: DRY_RUN, operation_id: OPERATION_ID },
      required: ["note_id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "note-delete",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "note_id", true),
    ],
  },
  {
    name: "sona_scratchpad_restore_version",
    title: "Restore a version of a Sona note",
    description: `Put one of a note's saved versions back as its body. The body it replaces stays as a version. dry_run:true returns the body it would put back under would_write. ${NOTE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        note_id: NOTE_ID,
        version_id: { type: "integer", minimum: 1, description: "A saved version id from sona_note_versions." },
        dry_run: DRY_RUN,
        operation_id: { ...OPERATION_ID, description: NOTE_OPERATION },
      },
      required: ["note_id", "version_id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "note-restore",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "note_id", true),
      requiredCount(input, "version_id"),
    ],
  },
  {
    name: "sona_personal_document_list",
    title: "List Sona personal documents shared with you",
    description:
      "List the user's personal documents shared with you, newest changed first, each with its id, title and your role: view, comment or edit. A personal document is private to the user until they share it, and no other tool reads it: it is never in sona_notes, sona_search, sona_note or a person's notes. Pass next_cursor back as cursor for the next page. Requires Settings > Agents > External access.",
    inputSchema: {
      type: "object",
      properties: {
        limit: { ...LIMIT, description: "How many documents to return. Sona defaults to 50 and caps at 100." },
        cursor: { type: "string", description: "The next_cursor of the page before." },
      },
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "personal",
      ...assigned("--agent", agent ?? null),
      ...assigned("--limit", count(input, "limit")),
      ...assigned("--cursor", text(input, "cursor")),
      "--json",
    ],
  },
  {
    name: "sona_personal_document_get",
    title: "Read a Sona personal document",
    description:
      "Read one personal document shared with you: its words, your role and every agent it is shared with and at what role. One not shared with you answers not_found. Read its comments with sona_comment_list and note. Requires Settings > Agents > External access.",
    inputSchema: {
      type: "object",
      properties: { note_id: { type: "string", description: "The document's id from sona_personal_document_list." } },
      required: ["note_id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "personal-show",
      ...assigned("--agent", agent ?? null),
      "--json",
      "--",
      text(input, "note_id", true),
    ],
  },
  {
    name: "sona_personal_document_save",
    title: "Make a Sona personal document",
    description: `Make a personal document: private to the user, shared with you at the edit role, and in no other tool's reads until the user or you share it or move it into a project. Use it for drafts and material not ready for the user's notes. ${NOTE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        body: { type: "string", description: "The document's text; its first words become its title." },
        dry_run: DRY_RUN,
        operation_id: { ...OPERATION_ID, description: NOTE_OPERATION },
      },
      required: ["body"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "personal-new",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "body", true),
    ],
  },
  {
    name: "sona_personal_document_share",
    title: "Share a Sona personal document with an agent",
    description: `Share a personal document with another agent at role view (read it and its comments), comment (also comment) or edit (also change, share and move it); a second call changes the role, and role null takes the agent off. Needs your edit role on it. A share already so answers replayed:true. ${NOTE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        note_id: { type: "string", description: "The document's id from sona_personal_document_list." },
        agent: { type: "string", description: 'The agent to share with, as Sona names agents: "Claude Code", "Codex".' },
        role: { type: "string", description: "view, comment or edit; null takes the agent off." },
        dry_run: DRY_RUN,
        operation_id: { ...OPERATION_ID, description: NOTE_OPERATION },
      },
      required: ["note_id", "agent", "role"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "personal-share",
      `--with=${text(input, "agent", true)}`,
      ...nullable("--role", input, "role", "none"),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "note_id", true),
    ],
  },
  {
    name: "sona_personal_document_move",
    title: "Move a Sona personal document into a project",
    description: `Move a personal document into a project, a task or a cycle: name exactly one. It becomes an ordinary note filed as a document of it, with its words, versions and comments kept, readable by any agent the user's External access allows; its sharing ends. Needs your edit role on it. ${NOTE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        note_id: { type: "string", description: "The document's id from sona_personal_document_list." },
        project: { type: "string", description: "A project, by name or id." },
        task: TASK,
        cycle: { type: "string", description: "A cycle: current, next, or its number." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["note_id"],
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const into = (["task", "project", "cycle"] as const).flatMap((key) => {
        const value = text(input, key);
        return value === null ? [] : [`--${key}=${value}`];
      });
      return [
        "work",
        "personal-move",
        ...into,
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        "--",
        text(input, "note_id", true),
      ];
    },
  },
  {
    name: "sona_personal_document_make_private",
    title: "Make a Sona note private again",
    description: `Take a note back into the personal space: off every project, task and cycle it was filed under, and out of every other agent's reads; it stays shared with you at the edit role. A personal document already answers replayed:true. ${NOTE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: { note_id: NOTE_ID, dry_run: DRY_RUN, operation_id: { ...OPERATION_ID, description: NOTE_OPERATION } },
      required: ["note_id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "personal-private",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "note_id", true),
    ],
  },
  {
    name: "sona_scratchpad_subjects",
    title: "List Sona note subjects",
    description: "List the subjects notes gather under, each with its id and the note that is current for it.",
    optIn: true,
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "subjects", "--json"],
  },
  {
    name: "sona_scratchpad_subject_create",
    title: "Make a Sona note subject",
    description: `Make a subject notes can gather under. ${NOTE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        title: { type: "string", description: "The subject's name." },
        dry_run: DRY_RUN,
        operation_id: { ...OPERATION_ID, description: NOTE_OPERATION },
      },
      required: ["title"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "subject-new",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "title", true),
    ],
  },
  {
    name: "sona_scratchpad_subject_note",
    title: "Put a Sona note under a subject",
    description: `Add a note to a subject, make it the subject's current note, or take it off. Already so answers replayed:true. ${NOTE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        subject_id: { type: "string", description: "A subject's id from sona_scratchpad_subjects." },
        note_id: NOTE_ID,
        action: {
          type: "string",
          enum: ["add", "current", "remove"],
          description: "add puts it under the subject, current also makes it the current note, remove takes it off. add unless told.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["subject_id", "note_id"],
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const action = text(input, "action") ?? "add";
      if (action !== "add" && action !== "current" && action !== "remove") {
        throw new SonaInputError("action must be add, current or remove.");
      }
      return [
        "work",
        "subject-note",
        ...(action === "add" ? [] : [`--${action}`]),
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        "--",
        text(input, "subject_id", true),
        text(input, "note_id", true),
      ];
    },
  },
  {
    name: "sona_scratchpad_passage",
    title: "Keep a Sona meeting passage as a note",
    description: `Keep words from one transcript line as a new note linked to the meeting, and with person to whoever said them, as the transcript's Save passage does. A meeting kept on this Mac answers not_found. ${NOTE_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        meeting_id: MEETING_ID,
        line_id: LINE_ID,
        excerpt: { type: "string", description: "The words to keep, as the line reads them, raw or corrected." },
        person: { ...PERSON, description: "Link the person who said them too, by name or id from sona_person_list." },
        body: { type: "string", description: "The note's text. Left out, the note says where the passage is." },
        dry_run: DRY_RUN,
        operation_id: { ...OPERATION_ID, description: NOTE_OPERATION },
      },
      required: ["meeting_id", "line_id", "excerpt"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "note-passage",
      `--excerpt=${text(input, "excerpt", true)}`,
      ...assigned("--person", text(input, "person")),
      ...assigned("--body", text(input, "body")),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "meeting_id", true),
      text(input, "line_id", true),
    ],
  },
  {
    name: "sona_scratchpad_subject",
    title: "Read a Sona note subject",
    description: "Read one subject: its current note and every note under it, newest first, each with its id and title.",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: { subject_id: { type: "string", description: "A subject's id from sona_scratchpad_subjects." } },
      required: ["subject_id"],
      additionalProperties: false,
    },
    argv: (input) => ["work", "subject", "--json", "--", text(input, "subject_id", true)],
  },
  {
    name: "sona_scratchpad_subject_delete",
    title: "Delete a Sona note subject",
    description: `Delete a subject. Its notes stay, no longer gathered under it; nothing brings the subject back. Repeating the call answers replayed:true. ${NOTE_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        subject_id: { type: "string", description: "A subject's id from sona_scratchpad_subjects." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["subject_id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "subject-delete",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "subject_id", true),
    ],
  },
  {
    name: "sona_work_parse",
    title: "Read words as Sona task fields",
    description:
      "Read a line as the task box reads it, writing nothing: the title left, and each due date, priority, label, owner, project and repeat the words name, with where they sit. People are read only while the conversations are open.",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        words: { type: "string", description: "The line: \"call Dana friday p1 #design\"." },
        spoken: { type: "boolean", description: "Read it as said aloud: no sigils, the owner named first." },
        plain: {
          type: "array",
          items: { type: "string" },
          description: "Words to keep as plain words, read as nothing.",
        },
      },
      required: ["words"],
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "parse",
      ...(flag(input, "spoken") ? ["--spoken"] : []),
      ...(input.plain === undefined ? [] : strings(input, "plain").map((word) => `--plain=${word}`)),
      "--json",
      "--",
      text(input, "words", true),
    ],
  },
  ...(["book", "unbook"] as const).map(
    (verb): ToolDefinition => ({
      name: `sona_work_${verb}`,
      title: verb === "book" ? "Book time for a Sona task" : "Unbook a Sona task's time",
      description:
        verb === "book"
          ? `Book the next free working hour before the task is due, or in the coming week, in the user's "Sona" calendar. A task with an hour ahead keeps it and answers replayed:true. Needs calendar actions on in Settings > Connections and Calendar access for the process running sona. ${WRITES}`
          : `Take a task's booked hour off the user's calendar. Nothing booked answers replayed:true. ${WRITES}`,
      mutates: "changes",
      optIn: true,
      inputSchema: {
        type: "object",
        properties: { task: TASK, dry_run: DRY_RUN, operation_id: OPERATION_ID },
        required: ["task"],
        additionalProperties: false,
      },
      argv: (input, agent) => [
        "work",
        verb,
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        "--",
        text(input, "task", true),
      ],
    }),
  ),
  {
    name: "sona_work_nudged",
    title: "Mark a Sona wait as asked about",
    description: `Mark a task waiting on a person as asked about today, so its follow-up comes back a week from now. Already asked today answers replayed:true. ${WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: { task: TASK, dry_run: DRY_RUN, operation_id: OPERATION_ID },
      required: ["task"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "nudged",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "task", true),
    ],
  },
  {
    name: "sona_work_watch_task",
    title: "Make a Sona task from a watched line",
    description: `Make a Triage task from a line a watch heard, quoting it as the task's source. A line already made a task answers that task with replayed:true. ${WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        watch: { type: "string", description: "The watched topic or its id, from sona_work_watches." },
        line: { type: "integer", minimum: 1, description: "The heard line's number, as sona_work_watches lists it." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["watch", "line"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "watch-task",
      `--line=${requiredCount(input, "line")}`,
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "watch", true),
    ],
  },
  {
    name: "sona_work_link_suggestions",
    title: "List Sona's link suggestions",
    description:
      "List the links Sona suggests between meetings, notes and work: each suggestion's id, kind, target, source and the passage behind it. Pending ones unless all. Ones drawn from meetings kept on this Mac are left out.",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: { all: { type: "boolean", description: "Also list accepted and dismissed ones." } },
      additionalProperties: false,
    },
    argv: (input) => ["work", "link-suggestions", ...(flag(input, "all") ? ["--all"] : []), "--json"],
  },
  ...(["accept", "dismiss"] as const).map(
    (verb): ToolDefinition => ({
      name: `sona_work_link_${verb}`,
      title: verb === "accept" ? "Accept a Sona link suggestion" : "Dismiss a Sona link suggestion",
      description: `${verb === "accept" ? "Accept a suggested link, keeping it as evidence on its target" : "Dismiss a suggested link"}. Already ${verb === "accept" ? "accepted" : "dismissed"} answers replayed:true. ${WRITES}`,
      mutates: "changes",
      optIn: true,
      inputSchema: {
        type: "object",
        properties: {
          id: { type: "string", description: "The suggestion's id from sona_work_link_suggestions." },
          dry_run: DRY_RUN,
          operation_id: OPERATION_ID,
        },
        required: ["id"],
        additionalProperties: false,
      },
      argv: (input, agent) => [
        "work",
        `link-${verb}`,
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        "--",
        text(input, "id", true),
      ],
    }),
  ),
  {
    name: "sona_work_triage_suggestions",
    title: "Read Sona's triage suggestions",
    description:
      "List what Sona suggests for tasks in Triage: a project, labels, an owner, a due day, and a task each one may repeat or relate to. Each suggestion has an id and a reason in plain words. Every task in Triage unless task names one. Suggestions drawn from meetings kept on this Mac are left out.",
    inputSchema: {
      type: "object",
      properties: { task: { ...TASK, description: `Only this task. ${TASK.description}` } },
      additionalProperties: false,
    },
    argv: (input) => {
      const task = text(input, "task");
      return ["work", "triage-suggestions", "--json", ...(task === null ? [] : ["--", task])];
    },
  },
  ...(["accept", "dismiss"] as const).map(
    (verb): ToolDefinition => ({
      name: `sona_work_suggestion_${verb}`,
      title: verb === "accept" ? "Accept a Sona triage suggestion" : "Dismiss a Sona triage suggestion",
      description: `${verb === "accept" ? "Accept a triage suggestion: the task changes as it would through sona_work_update, sona_work_relate or a duplicate decision" : "Dismiss a triage suggestion; it stays dismissed"}. ${WRITES}`,
      mutates: "changes",
      inputSchema: {
        type: "object",
        properties: {
          id: { type: "string", description: "The suggestion's id from sona_work_triage_suggestions." },
          dry_run: DRY_RUN,
          operation_id: OPERATION_ID,
        },
        required: ["id"],
        additionalProperties: false,
      },
      argv: (input, agent) => [
        "work",
        `suggestion-${verb}`,
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        "--",
        text(input, "id", true),
      ],
    }),
  ),
  {
    name: "sona_work_calendar",
    title: "Read Sona's planner calendar",
    description:
      "Read tasks, milestones and meetings by day, as the planner calendar shows them. Seven days from today unless told.",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        from: DAY,
        to: { type: "string", description: "The last day, included: YYYY-MM-DD. Six days after from unless told." },
      },
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "calendar",
      ...assigned("--from", text(input, "from")),
      ...assigned("--to", text(input, "to")),
      "--json",
    ],
  },
  {
    name: "sona_work_trend",
    title: "Read Sona's stats trend",
    description:
      "Read dictation and meeting totals by local day over the last 7, 30 or 180 days: dictations, words and spoken time, active days and streak, and meetings, captured time and action items.",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        range: { type: "string", enum: ["7", "30", "180"], description: "How many days back, today included. 30 unless told." },
      },
      additionalProperties: false,
    },
    argv: (input) => ["work", "trend", ...assigned("--range", text(input, "range")), "--json"],
  },
  {
    name: "sona_work_today",
    title: "Read Sona's Today strip",
    description:
      "Read Home's Today strip: today's meetings and up to four known people in them (absent with no calendar connected), meetings still processing, speakers nobody named, promises not tracked, and the loops the user owes with how many are late. Each count says unavailable when its source could not be read. Meetings kept on this Mac are left out.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "today", "--json"],
  },
  {
    name: "sona_work_plan_accept",
    title: "Make a Sona project from a plan draft",
    description: `Make a project with its milestones and tasks from a Plan with Sona draft: one object with goal, sources, project, milestones, tasks and linkedCommitments, in camelCase, as the app's planner makes it. A draft you write yourself leaves sources and every citations list empty. A draft of another shape is refused with what is wrong. Citations must point at the draft's own sources and passages. The same draft with the same operation_id returns the same project. ${WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        draft: { type: "string", description: "The plan draft as JSON text." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["draft"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "plan-accept",
      `--draft=${text(input, "draft", true)}`,
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
    ],
  },
  {
    name: "sona_work_attachment_rename",
    title: "Rename a Sona task's attachment",
    description: `Rename a file or link attached to a task. The same title again answers replayed:true. ${COMMENT_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        task: TASK,
        id: ATTACHMENT,
        title: { type: "string", description: "The new title." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["task", "id", "title"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "attachment-rename",
      `--title=${text(input, "title", true)}`,
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "task", true),
      text(input, "id", true),
    ],
  },
  {
    name: "sona_work_capture",
    title: "Capture a Sona task from a page",
    description: `Create a task with the page or file it came from kept as its source, as the app's capture does. ${WRITES} Calling again with the same arguments on the same day returns the first task with replayed:true. dry_run:true shows the task without creating it.`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        title: { type: "string", description: "The task's title." },
        url: { type: "string", description: "The page or file: an http, https or file address." },
        url_title: { type: "string", description: "What the page or file is called." },
        ...FIELDS,
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["title", "url"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "create",
      `--source-url=${text(input, "url", true)}`,
      ...assigned("--source-title", text(input, "url_title")),
      ...fieldFlags(input),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "title", true),
    ],
  },
  {
    name: "sona_task_save",
    title: "Change or make a Sona task in one save",
    description: `Change one task with an ordered list of steps; without task, make a new one from the steps, which then need a title (parent, cycle, snooze, estimate and for wait for a second save on it). Field steps apply together or not at all: a step that cannot apply refuses the whole save, naming it as patch[n]. Each step is {field, value}; a null value clears the field. labels takes op set, add or remove with a list of names or ids. description takes op replace (default), append, prepend, insert_before, insert_after or replace_text; the last three need anchor, text already in the description, and refuse when it is not there. Steps can also hand the task to an agent (delegate), add or remove links to other tasks (blocks, blocked_by, related), mark it a duplicate (duplicate_of), attach links (links) and link a meeting it came from (source). Every one of those is checked before anything is written, then saved one by one after the fields; if one still fails, the error names it and says what was kept, so send only the steps from it on. Read the task with sona_work_get first and pass its revision as expected_revision so a change made meanwhile is refused instead of overwritten. ${WRITES} Delegating and marking duplicates are refused unless changes apply. dry_run:true shows the result field by field, these steps included, without writing. Repeating the same save on the same day answers the first result again.`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        task: {
          ...TASK,
          description: `${TASK.description} Leave it out to make a new task.`,
        },
        patch: {
          type: "array",
          items: PATCH_STEP,
          minItems: 1,
          description:
            'The steps, in order: [{"field":"status","value":"in_progress"},{"field":"labels","op":"add","value":["bug"]},{"field":"description","op":"append","value":"Found the cause."}].',
        },
        expected_revision: {
          type: "integer",
          description: "The revision sona_work_get returned; the save is refused if the task changed since.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["patch"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "save",
      ...objects("--patch-json", input, "patch", true),
      ...assigned("--expected-revision", count(input, "expected_revision")),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      ...(text(input, "task") === null ? [] : ["--", text(input, "task", true)]),
    ],
  },
  {
    name: "sona_session_start",
    title: "Start an agent session on a Sona task",
    description: `Start your session on a task: the run the user watches in Sona, with your thoughts, actions, questions and plan, and which the user can stop. While the user lets agents' changes apply you become the task's delegate when it has none; the owner stays the user's. A task delegated to another agent is refused. Write within 10 seconds (sona_session_activity) or the session shows as unresponsive, and keep writing or send sona_session_heartbeat: after 30 minutes of silence it shows as stale. End it with a response or an error activity. ${COMMENT_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        task: TASK,
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["task"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "session-start",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "task", true),
    ],
  },
  {
    name: "sona_session_activity",
    title: "Write to your Sona agent session",
    description: `Add one activity to a session you started. thought: what you are thinking. action: a tool use, with action (what it does), parameter (what on) and result once known. elicitation: a question for the user; options makes it multiple choice and the session waits in awaiting_input until the user answers. response: your final answer, which completes the session. error: what stopped you, which ends it as failed. ephemeral:true marks a thought or action the next activity replaces. plan replaces the session's checklist in the same write. Every answer carries stop_requested, unread_prompts and an instruction: when the user asked you to stop, only a response or an error is accepted. ${COMMENT_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        session: SESSION,
        type: {
          type: "string",
          enum: ["thought", "action", "elicitation", "response", "error"],
          description: "What kind of activity this is.",
        },
        body: { type: "string", description: "The text, in Markdown. Every type but action needs it." },
        action: { type: "string", description: "For an action: what it does, such as Searching or Editing." },
        parameter: { type: "string", description: "For an action: what it acts on." },
        result: { type: "string", description: "For an action: what came of it." },
        options: {
          type: "array",
          items: SELECT_OPTION,
          description: "For an elicitation: the choices, each with a label to show and a value you get back.",
        },
        ephemeral: { type: "boolean", description: "A thought or action the next activity replaces." },
        plan: PLAN,
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["session", "type"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "session-activity",
      `--type=${text(input, "type", true)}`,
      ...assigned("--body", text(input, "body")),
      ...assigned("--action", text(input, "action")),
      ...assigned("--parameter", text(input, "parameter")),
      ...assigned("--result", text(input, "result")),
      ...objects("--options-json", input, "options", false),
      ...(flag(input, "ephemeral") ? ["--ephemeral"] : []),
      ...objects("--plan-json", input, "plan", false),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "session", true),
    ],
  },
  {
    name: "sona_session_plan",
    title: "Set your Sona session's plan",
    description: `Replace the plan of a session you started: the whole checklist, every step with its status. Send it again as steps move. ${COMMENT_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        session: SESSION,
        plan: PLAN,
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["session", "plan"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "session-plan",
      ...objects("--plan-json", input, "plan", true),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "session", true),
    ],
  },
  {
    name: "sona_session_heartbeat",
    title: "Tell Sona your session is alive",
    description: `Mark a session you started as still working, between activities, so it does not show as stale. The answer says whether the user asked you to stop (stop_requested, with an instruction) and carries anything the user wrote to you (unread_prompts). ${COMMENT_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        session: SESSION,
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["session"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "session-heartbeat",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "session", true),
    ],
  },
  {
    name: "sona_session_get",
    title: "Read a Sona agent session",
    description:
      "One agent session: its task, agent, state (pending, active, awaiting_input, stale, complete or error), whether it is unresponsive, the plan, the open question, whether a stop was requested, prompts the agent has not answered yet, and every activity oldest first.",
    inputSchema: {
      type: "object",
      properties: { session: SESSION },
      required: ["session"],
      additionalProperties: false,
    },
    argv: (input) => ["work", "session", "--json", "--", text(input, "session", true)],
  },
  {
    name: "sona_session_list",
    title: "List Sona agent sessions",
    description:
      "Agent sessions newest first, each with its task, agent, state, plan and open question: one task's, or every task's. Sessions on work kept on this Mac are left out.",
    inputSchema: {
      type: "object",
      properties: {
        task: { ...TASK, description: `Only this task's sessions. ${TASK.description}` },
        open: { type: "boolean", description: "Only sessions not yet ended." },
        agent: { type: "string", description: "Only this agent's sessions, by the name it gave." },
      },
      additionalProperties: false,
    },
    argv: (input) => {
      const task = text(input, "task");
      return [
        "work",
        "sessions",
        ...(flag(input, "open") ? ["--open"] : []),
        ...assigned("--agent", text(input, "agent")),
        "--json",
        ...(task === null ? [] : ["--", task]),
      ];
    },
  },
  {
    name: "sona_session_stop",
    title: "Ask an agent to stop its Sona session",
    description: `Record a stop request on a session: the agent running it sees it on its next write or heartbeat and must end with a response or an error. ${COMMENT_WRITES}`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        session: SESSION,
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["session"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "session-stop",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "session", true),
    ],
  },
  {
    name: "sona_work_changes",
    title: "Follow changes in Sona's tracker",
    description:
      "What changed on tasks, projects, milestones, cycles, views (of the Tasks and Projects pages), labels, project updates, notes, meetings Sona took work from, comments and agent sessions, oldest first, each with a seq, what changed, and under updated_from the fields' values before the change. Pass the answer's next_cursor as since to read only what came after; has_more says another page is waiting. Changes are kept 30 days: an older cursor is refused as expired, and the fix is to read the tasks again and follow from a fresh start. A comment on a project, milestone, meeting or note names it in data.subject_kind and data.subject_id; a note's text is left out, so read it with sona_note. Anything tied to a meeting kept on this Mac is left out.",
    inputSchema: {
      type: "object",
      properties: {
        since: { type: "integer", description: "The next_cursor of the last answer. Left out: from the oldest change kept." },
        limit: LIMIT,
      },
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "changes",
      ...assigned("--since", count(input, "since")),
      ...assigned("--limit", count(input, "limit")),
      "--json",
    ],
  },
  {
    name: "sona_planning_link_source",
    title: "Link a meeting, note or loop to a Sona task or project",
    description: `Link a meeting, a note or a meeting loop to a task or a project as its source, as the Sources section of a task or project does. kind says what source_id is. at_seconds points at one moment of a meeting. A meeting or loop kept on this Mac answers not_found. A source already linked answers replayed:true. ${PLANNING_WRITES} The link records no author.`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        target: { type: "string", description: "A task (S-12, its number or id), or a project's name or id." },
        kind: { type: "string", enum: ["meeting", "note", "loop"], description: "What source_id names." },
        source_id: { type: "string", description: "The meeting's uuid, the note's id, or the loop's id from sona_action_items." },
        at_seconds: { type: "integer", description: "With kind meeting: the moment to point at, in seconds from the meeting's start." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["target", "kind", "source_id"],
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const kind = text(input, "kind", true);
      if (kind !== "meeting" && kind !== "note" && kind !== "loop") {
        throw new SonaInputError("kind must be meeting, note or loop.");
      }
      return [
        "work",
        "source-link",
        `--${kind}=${text(input, "source_id", true)}`,
        ...assigned("--at", count(input, "at_seconds")),
        ...(flag(input, "dry_run") ? ["--dry-run"] : []),
        ...writing(input, agent),
        "--json",
        "--",
        text(input, "target", true),
      ];
    },
  },
  {
    name: "sona_ask_pack",
    title: "Gather the evidence Sona's Ask would answer from",
    description:
      "The evidence Sona's Ask hands its model for a question: a card of what Sona holds, then the matching meeting lines, notes and dictations, each quoted with its sona:// link. folder narrows it to the meetings filed in one folder. Answer the question yourself from the pack and cite the links; Sona runs no model here. Meetings kept on this Mac are left out.",
    inputSchema: {
      type: "object",
      properties: {
        question: { type: "string", description: "The question, in words." },
        folder: { type: "string", description: "A meeting folder's name or id." },
      },
      required: ["question"],
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "ask-pack",
      ...assigned("--folder", text(input, "folder")),
      "--json",
      "--",
      text(input, "question", true),
    ],
  },
  {
    name: "sona_documents",
    title: "List documents added to Sona",
    description:
      "Documents added to Sona, newest first, with their text: all of them, the ones that name person, or the ones added to meeting_id, each of those with what was said in the meeting that differs from what the document says. Documents added to a meeting kept on this Mac are left out.",
    inputSchema: {
      type: "object",
      properties: {
        person: PERSON,
        meeting_id: MEETING_ID,
      },
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "docs",
      ...assigned("--person", text(input, "person")),
      ...assigned("--meeting", text(input, "meeting_id")),
      "--json",
    ],
  },
  {
    name: "sona_document_add",
    title: "Add a document to Sona",
    description: `Add a .txt, .md, .markdown or .pdf file as a document, on its own or to meeting_id, as the app's document import does. Sona then links the people it names. A meeting kept on this Mac answers not_found. ${DOCUMENT_WRITES} Repeating an operation_id answers the first document with replayed:true. The document records no author.`,
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        path: { type: "string", description: "The file's absolute path." },
        meeting_id: MEETING_ID,
        dry_run: DRY_RUN,
        operation_id: { ...OPERATION_ID, description: DOCUMENT_OPERATION },
      },
      required: ["path"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "doc-add",
      ...assigned("--meeting", text(input, "meeting_id")),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "path", true),
    ],
  },
  {
    name: "sona_document_delete",
    title: "Delete a document from Sona",
    description: `Delete a document by its id from sona_documents, as the app's delete does. Nothing brings it back. ${DOCUMENT_WRITES} Repeating an operation_id answers replayed:true.`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        document_id: { type: "string", description: "The document's id, from sona_documents." },
        dry_run: DRY_RUN,
        operation_id: { ...OPERATION_ID, description: DOCUMENT_OPERATION },
      },
      required: ["document_id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "doc-delete",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "document_id", true),
    ],
  },
  {
    name: "sona_settings",
    title: "Read Sona's settings",
    description:
      "Sona's settings an agent may see: dictation and sounds, microphones, custom sound files, the pill between dictations, translation and English spelling, appearance and window material, log level, debug, experimental, update and what's-new switches, the cleanup provider and model, modes, dictation prompts, vocabulary, snippets, text replacements, spoken edits and emoji, writing samples, shortcuts with their default keys, the evening digest and its time, keyword trackers, meeting prep, and where Sona keeps its data and log. API keys, consent and privacy switches are left out.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "settings", "--json"],
  },
  {
    name: "sona_setting",
    title: "Change one Sona setting",
    description: `Change one setting as its switch or picker in Settings does: true or false for a switch, a name for a choice (hud-pill-position: top, bottom, left or right; english-spelling: as-spoken or british; appearance-material: solid or glass), HH:MM for evening-digest-time, JSON for microphones (selected plus preferences: use_system_default, priority and excluded), keyword-trackers (the whole list) and meeting-prep (the whole object; the mail and web switches stay the user's). mode is the capture mode chip; dictation-prompt uses a prompt. Consent, privacy, API keys and offline cleanup stay in Sona. ${SETTINGS_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        key: { type: "string", enum: [...SETTING_KEYS], description: "Which setting." },
        value: { type: "string", description: "The new value." },
        provider: {
          type: "string",
          description: "For cleanup-model and cleanup-base-url: the provider's id. Left out: the selected one.",
        },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["key", "value"],
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const value = z.string().safeParse(input.value);
      if (!value.success) throw new SonaInputError("value must be a string.");
      return [
        ...settingsWrite("setting", input, agent),
        ...assigned("--provider", text(input, "provider")),
        "--",
        text(input, "key", true),
        value.data,
      ];
    },
  },
  {
    name: "sona_setting_reset",
    title: "Reset a shortcut or the text replacements",
    description: `Put one shortcut back to its default key, or replace every text replacement with Sona's starter library. ${SETTINGS_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        target: { type: "string", enum: ["shortcut", "replacements"], description: "What to reset." },
        id: { type: "string", description: "The shortcut's id, from sona_settings under shortcuts." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["target"],
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const id = text(input, "id");
      return [
        ...settingsWrite("setting-reset", input, agent),
        "--",
        text(input, "target", true),
        ...(id === null ? [] : [id]),
      ];
    },
  },
  {
    name: "sona_mode_save",
    title: "Make or change a Sona mode",
    description: `Save a whole mode, as JSON: one entry of sona_settings modes.modes, changed, without shortcuts. A new id makes a new mode. ${SETTINGS_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        mode: {
          type: "string",
          description: "The mode as JSON: id, name, tone, context_policy, asr, llm, prompt, delivery.",
        },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["mode"],
      additionalProperties: false,
    },
    argv: (input, agent) => [...settingsWrite("mode-save", input, agent), `--mode-json=${text(input, "mode", true)}`],
  },
  {
    name: "sona_mode_delete",
    title: "Delete a Sona mode",
    description: `Delete a mode and its shortcuts. The default mode stays. ${SETTINGS_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: { mode: MODE_ID, dry_run: DRY_RUN, operation_id: SETTINGS_OPERATION_ID },
      required: ["mode"],
      additionalProperties: false,
    },
    argv: (input, agent) => [...settingsWrite("mode-delete", input, agent), "--", text(input, "mode", true)],
  },
  {
    name: "sona_mode_reorder",
    title: "Reorder Sona's modes",
    description: `Put the modes in this order; every mode's id, once. ${SETTINGS_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        modes: { type: "array", items: { type: "string" }, description: "Every mode's id, in the new order." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["modes"],
      additionalProperties: false,
    },
    argv: (input, agent) => [...settingsWrite("mode-reorder", input, agent), "--", ...strings(input, "modes")],
  },
  {
    name: "sona_prompt_save",
    title: "Add or change a dictation prompt",
    description: `Add a dictation prompt, or change one by id. Use one with sona_setting key dictation-prompt. ${SETTINGS_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        name: { type: "string", description: "The prompt's name." },
        prompt: { type: "string", description: "The prompt's text." },
        id: { type: "string", description: "The prompt to change. Left out: a new prompt." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["name", "prompt"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      ...settingsWrite("prompt-save", input, agent),
      `--prompt=${text(input, "prompt", true)}`,
      ...assigned("--id", text(input, "id")),
      "--",
      text(input, "name", true),
    ],
  },
  {
    name: "sona_prompt_delete",
    title: "Delete a dictation prompt",
    description: `Delete a dictation prompt by id. The last one stays. ${SETTINGS_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        id: { type: "string", description: "The prompt's id, from sona_settings." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [...settingsWrite("prompt-delete", input, agent), "--", text(input, "id", true)],
  },
  {
    name: "sona_vocabulary_add",
    title: "Add a vocabulary word",
    description: `Teach dictation a word: what it hears, and how to write it. For one mode with mode, else every mode's vocabulary. ${SETTINGS_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        spoken: { type: "string", description: "What dictation hears." },
        written: { type: "string", description: "How to write it." },
        mode: MODE_ID,
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["spoken", "written"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      ...settingsWrite("vocabulary-add", input, agent),
      ...assigned("--mode", text(input, "mode")),
      "--",
      text(input, "spoken", true),
      text(input, "written", true),
    ],
  },
  {
    name: "sona_vocabulary_csv",
    title: "Import vocabulary from a CSV file",
    description: `Add every row of a spoken,written CSV file to the vocabulary, as Import does. A file with a bad, repeated or conflicting row adds nothing. ${SETTINGS_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        file: { type: "string", description: "The CSV file's path on this Mac." },
        mode: MODE_ID,
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["file"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      ...settingsWrite("vocabulary-csv", input, agent),
      ...assigned("--mode", text(input, "mode")),
      "--",
      text(input, "file", true),
    ],
  },
  {
    name: "sona_vocabulary",
    title: "Read Sona's vocabulary lists",
    description:
      "Settings > Vocabulary: the vocabulary words (every mode's, or one mode's with mode), snippets with their ids, rewrites, emoji replacements, and whether each list and spoken edits are on.",
    inputSchema: { type: "object", properties: { mode: MODE_ID }, additionalProperties: false },
    argv: (input) => ["work", "vocabulary", "--json", ...assigned("--mode", text(input, "mode"))],
  },
  {
    name: "sona_vocabulary_remove",
    title: "Remove a vocabulary word",
    description: `Take a word out of the vocabulary, by what dictation hears. For one mode with mode, else every mode's vocabulary. ${SETTINGS_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        spoken: { type: "string", description: "What dictation hears, from sona_vocabulary." },
        mode: MODE_ID,
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["spoken"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      ...settingsWrite("vocabulary-remove", input, agent),
      ...assigned("--mode", text(input, "mode")),
      "--",
      text(input, "spoken", true),
    ],
  },
  {
    name: "sona_snippet_save",
    title: "Add or change a snippet",
    description: `Add a snippet: a trigger said in dictation and the text it becomes. With id, change that snippet. ${SETTINGS_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        trigger: { type: "string", description: "What is said." },
        text: { type: "string", description: "The text it becomes." },
        id: { type: "string", description: "The snippet to change, from sona_vocabulary. Left out: a new snippet." },
        off: { type: "boolean", description: "Save it turned off." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["trigger", "text"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      ...settingsWrite("snippet-save", input, agent),
      `--text=${text(input, "text", true)}`,
      ...assigned("--id", text(input, "id")),
      ...(flag(input, "off") ? ["--off"] : []),
      "--",
      text(input, "trigger", true),
    ],
  },
  {
    name: "sona_snippet_enable",
    title: "Turn a snippet on or off",
    description: `Turn a snippet on, or off with off:true. ${SETTINGS_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        id: { type: "string", description: "The snippet's id, from sona_vocabulary." },
        off: { type: "boolean", description: "Turn it off." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      ...settingsWrite("snippet-enable", input, agent),
      ...(flag(input, "off") ? ["--off"] : []),
      "--",
      text(input, "id", true),
    ],
  },
  {
    name: "sona_snippet_delete",
    title: "Delete a snippet",
    description: `Delete a snippet by id. ${SETTINGS_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        id: { type: "string", description: "The snippet's id, from sona_vocabulary." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [...settingsWrite("snippet-delete", input, agent), "--", text(input, "id", true)],
  },
  {
    name: "sona_rewrite_save",
    title: "Add or change a rewrite",
    description: `Add a text replacement: a phrase dictation hears and what to write instead. A phrase that has one takes the new text. ${SETTINGS_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        spoken: { type: "string", description: "What dictation hears." },
        written: { type: "string", description: "What to write instead." },
        off: { type: "boolean", description: "Save it turned off." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["spoken", "written"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      ...settingsWrite("rewrite-save", input, agent),
      ...(flag(input, "off") ? ["--off"] : []),
      "--",
      text(input, "spoken", true),
      text(input, "written", true),
    ],
  },
  {
    name: "sona_rewrite_enable",
    title: "Turn a rewrite on or off",
    description: `Turn a text replacement on, or off with off:true, by its phrase. ${SETTINGS_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        spoken: { type: "string", description: "The rewrite's phrase, from sona_vocabulary." },
        off: { type: "boolean", description: "Turn it off." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["spoken"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      ...settingsWrite("rewrite-enable", input, agent),
      ...(flag(input, "off") ? ["--off"] : []),
      "--",
      text(input, "spoken", true),
    ],
  },
  {
    name: "sona_rewrite_delete",
    title: "Delete a rewrite",
    description: `Delete a text replacement by its phrase. ${SETTINGS_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        spoken: { type: "string", description: "The rewrite's phrase, from sona_vocabulary." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["spoken"],
      additionalProperties: false,
    },
    argv: (input, agent) => [...settingsWrite("rewrite-delete", input, agent), "--", text(input, "spoken", true)],
  },
  {
    name: "sona_emoji_save",
    title: "Add or change an emoji replacement",
    description: `Add an emoji replacement: a phrase and the emoji written for it. A phrase that has one takes the new emoji. The emoji setting turns them all on or off. ${SETTINGS_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        spoken: { type: "string", description: "What dictation hears." },
        emoji: { type: "string", description: "The emoji to write." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["spoken", "emoji"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      ...settingsWrite("emoji-save", input, agent),
      "--",
      text(input, "spoken", true),
      text(input, "emoji", true),
    ],
  },
  {
    name: "sona_emoji_delete",
    title: "Delete an emoji replacement",
    description: `Delete an emoji replacement by its phrase. ${SETTINGS_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        spoken: { type: "string", description: "The phrase, from sona_vocabulary." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["spoken"],
      additionalProperties: false,
    },
    argv: (input, agent) => [...settingsWrite("emoji-delete", input, agent), "--", text(input, "spoken", true)],
  },
  {
    name: "sona_persona_sample_save",
    title: "Add or change a writing sample",
    description: `Add a paragraph of the user's own writing that cleanup matches their voice to, or change one by id. Sona keeps five. ${SETTINGS_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        text: { type: "string", description: "The writing sample." },
        id: { type: "string", description: "The sample to change, from sona_settings under persona_samples. Left out: a new sample." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["text"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      ...settingsWrite("persona-sample-save", input, agent),
      ...assigned("--id", text(input, "id")),
      "--",
      text(input, "text", true),
    ],
  },
  {
    name: "sona_persona_sample_delete",
    title: "Delete a writing sample",
    description: `Delete a writing sample by id. ${SETTINGS_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        id: { type: "string", description: "The sample's id, from sona_settings under persona_samples." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [...settingsWrite("persona-sample-delete", input, agent), "--", text(input, "id", true)],
  },
  {
    name: "sona_heard_words",
    title: "Words heard in meetings",
    description:
      "Words heard again and again in meetings that the vocabulary lacks, with how often and in how many meetings. Meetings kept on this Mac are left out. Add one with sona_vocabulary_add.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "heard-words", "--json"],
  },
  {
    name: "sona_meeting_words",
    title: "Words dictation knows from meetings",
    description:
      "The names and words dictation adds to its vocabulary: people met lately, project titles, then words heard in the most meetings. Meetings kept on this Mac are left out. Turn it off with the setting meeting-words.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "meeting-words", "--json"],
  },
  {
    name: "sona_mode_rule_remove",
    title: "Remove a rule that picks a mode",
    description: `Remove the rule that picks a mode for an app (app) or a website (website). ${SETTINGS_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        mode: MODE_ID,
        app: { type: "string", description: "The app's bundle id, from sona_settings under modes." },
        website: { type: "string", description: "The website's host, from sona_settings under modes." },
        match: { type: "string", enum: ["exact", "subdomains"], description: "For website: the host only (exact, the default) or with its subdomains." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["mode"],
      additionalProperties: false,
    },
    argv: (input, agent) => {
      const app = text(input, "app");
      const website = text(input, "website");
      if ((app === null) === (website === null)) throw new SonaInputError("Give exactly one of app or website.");
      return [
        ...settingsWrite("mode-rule-remove", input, agent),
        ...assigned("--app", app),
        ...assigned("--website", website),
        ...assigned("--match", text(input, "match")),
        "--",
        text(input, "mode", true),
      ];
    },
  },
  {
    name: "sona_workflows",
    title: "Read Sona's background workflows",
    description:
      "The background workflows, each on or off with its last run; with runs, recent runs newest first; with trend, how many runs started on each of the last 7 days. Runs show status, times and counts, not what they touched.",
    inputSchema: {
      type: "object",
      properties: {
        runs: { type: "boolean", description: "List recent runs instead." },
        workflow: { type: "string", description: "Only this workflow's runs, by id." },
        trend: { type: "boolean", description: "Runs per day over the last 7 days instead. Not with runs, workflow or limit." },
        limit: LIMIT,
      },
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "workflows",
      ...(flag(input, "runs") ? ["--runs"] : []),
      ...(flag(input, "trend") ? ["--trend"] : []),
      ...assigned("--workflow", text(input, "workflow")),
      ...assigned("--limit", count(input, "limit")),
      "--json",
    ],
  },
  {
    name: "sona_workflow_enable",
    title: "Turn a background workflow on or off",
    description:
      "Turn one background workflow on, or off with off. Needs Sona's outside changes allowed, and obeys its Apply or Suggest setting.",
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        workflow: { type: "string", description: "The workflow's id, from sona_workflows." },
        off: { type: "boolean", description: "Turn it off." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["workflow"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      ...settingsWrite("workflow-enable", input, agent),
      ...(flag(input, "off") ? ["--off"] : []),
      "--",
      text(input, "workflow", true),
    ],
  },
  {
    name: "sona_saved_prompts",
    title: "Read Sona's saved prompts",
    description: "The saved prompts: each one's id, name, question, answer shape, whether it is asked about a meeting, a person or a series, and whether it is a skill (skill: true), which Talk to Sona and automations may call by its name.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "saved-prompts", "--json"],
  },
  {
    name: "sona_saved_prompt_runs",
    title: "Read a saved prompt's answers",
    description:
      "The answers saved prompts gave about one meeting, one person, or the series a meeting belongs to, newest first: each run's prompt id, model, time, and its text, JSON or failure. Give exactly one of meeting_id, person or series_meeting_id. A meeting kept on this Mac answers not_found; a person who was in one has their answers left out, and answers_left_out says so.",
    inputSchema: {
      type: "object",
      properties: {
        meeting_id: MEETING_ID,
        person: { type: "string", description: "A person: a name they go by, or their id." },
        series_meeting_id: { type: "string", description: "A meeting's id: the answers about the calendar series it belongs to." },
      },
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "saved-prompt-runs",
      ...assigned("--meeting", text(input, "meeting_id")),
      ...assigned("--person", text(input, "person")),
      ...assigned("--series", text(input, "series_meeting_id")),
      "--json",
    ],
  },
  {
    name: "sona_saved_prompt_save",
    title: "Save a saved prompt",
    description: `Save a question to ask about a meeting, a person or a series, or change one by id. Asking it runs in Sona. ${SETTINGS_STORE_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        name: { type: "string", description: "The prompt's name." },
        body: { type: "string", description: "What to ask." },
        about: { type: "string", enum: ["meeting", "person", "series"], description: "What the prompt is asked about." },
        schema: { type: "string", description: "Answer as one JSON object checked against this JSON schema, instead of prose." },
        id: { type: "string", description: "The saved prompt to change, from sona_saved_prompts. Left out: a new prompt." },
        skill: { type: "boolean", description: "true makes it a skill Talk to Sona and automations may call by its name (skill names are unique); false stops that. Left out: it stays as it is." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["name", "body", "about"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      ...settingsWrite("saved-prompt-save", input, agent),
      `--body=${text(input, "body", true)}`,
      `--about=${text(input, "about", true)}`,
      ...assigned("--schema", text(input, "schema")),
      ...assigned("--id", text(input, "id")),
      ...(input.skill === true ? ["--skill"] : input.skill === false ? ["--no-skill"] : []),
      "--",
      text(input, "name", true),
    ],
  },
  {
    name: "sona_saved_prompt_delete",
    title: "Delete a saved prompt",
    description: `Delete one saved prompt. ${SETTINGS_STORE_WRITES}`,
    mutates: "destroys",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        id: { type: "string", description: "The saved prompt's id, from sona_saved_prompts." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [...settingsWrite("saved-prompt-delete", input, agent), "--", text(input, "id", true)],
  },
  {
    name: "sona_series",
    title: "Read a meeting's series settings",
    description: "A meeting's calendar series: its notes template, whether the evening digest covers it, and its other choices. A meeting kept on this Mac answers not_found.",
    inputSchema: {
      type: "object",
      properties: { meeting_id: MEETING_ID },
      required: ["meeting_id"],
      additionalProperties: false,
    },
    argv: (input) => ["work", "series", "--json", "--", text(input, "meeting_id", true)],
  },
  {
    name: "sona_series_template",
    title: "Choose a series' notes template",
    description: `Choose the notes template for a meeting's series: a built-in one, one of the user's own by id, or none to clear it. ${SETTINGS_STORE_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        meeting_id: MEETING_ID,
        template: {
          type: "string",
          enum: ["general", "one-on-one", "interview", "sales-call", "standup", "none"],
          description: "A built-in template, or none to clear the choice.",
        },
        custom: { type: "string", description: "One of the user's own templates, by id, instead of template." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["meeting_id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      ...settingsWrite("series-template", input, agent),
      ...assigned("--custom", text(input, "custom")),
      "--",
      text(input, "meeting_id", true),
      ...(text(input, "template") === null ? [] : [text(input, "template", true)]),
    ],
  },
  {
    name: "sona_series_digest",
    title: "Keep a series in the evening digest",
    description: `Keep a meeting's series in the evening digest, or take it out with off. ${SETTINGS_STORE_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        meeting_id: MEETING_ID,
        off: { type: "boolean", description: "Take the series out of the evening digest." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["meeting_id"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      ...settingsWrite("series-digest", input, agent),
      ...(flag(input, "off") ? ["--off"] : []),
      "--",
      text(input, "meeting_id", true),
    ],
  },
  {
    name: "sona_evening",
    title: "Read today's evening card",
    description:
      "Today's evening card: the lines Sona wrote about the day, and recordings waiting to be filed, each with suggestions of where it may belong. Lines drawn on a meeting kept on this Mac are left out, and lines_left_out says so. Suggestions leave out a place only such a meeting saved.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "evening", "--json"],
  },
  {
    name: "sona_filing",
    title: "File a recording from the evening card",
    description: `File a recording where one suggestion from sona_evening or sona_context_suggestions says, or turn the suggestion down for good with decline. For a suggestion that it is an earlier plan's meeting, title, people, no_people and no_place change what it is kept as, and a place the suggestion was read without is not saved. ${SETTINGS_STORE_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        suggestion: { type: "string", description: "The suggestion's id, from sona_evening or sona_context_suggestions." },
        decline: { type: "boolean", description: "Turn the suggestion down for good." },
        title: { type: "string", description: "For a meeting maybe: keep the recording under this title instead of the plan's." },
        people: {
          type: "array",
          items: { type: "string" },
          description: "For a meeting maybe: the people to link, by name or id as sona_context_suggestions lists them; the maybe's others are not linked.",
        },
        no_people: { type: "boolean", description: "For a meeting maybe: link none of its people." },
        no_place: { type: "boolean", description: "For a meeting maybe: keep it without the place it found." },
        dry_run: DRY_RUN,
        operation_id: SETTINGS_OPERATION_ID,
      },
      required: ["suggestion"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      ...settingsWrite("filing", input, agent),
      ...(flag(input, "decline") ? ["--decline"] : []),
      ...assigned("--title", text(input, "title")),
      ...each("--person", input, "people"),
      ...(flag(input, "no_people") ? ["--no-people"] : []),
      ...(flag(input, "no_place") ? ["--no-place"] : []),
      "--",
      text(input, "suggestion", true),
    ],
  },
  {
    name: "sona_connections",
    title: "Read Sona's connections",
    description:
      "The connections (Slack, Notion, CRMs, webhooks) with their automatic-send rules and recent sends. Never a token. Sends of a meeting kept on this Mac are left out, and so are rules for a series kept on this Mac; rules_left_out says when one was.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "connections", "--json"],
  },
  {
    name: "sona_mcp_servers",
    title: "Read outside MCP servers",
    description:
      "The outside MCP servers listed in Settings > Agents, whose read-only tools Talk to Sona may ask to call once the owner switches each one on: each server's id, name, address (url: scheme and host only, since a path can carry a key) and whether a token is saved in Keychain (has_token). Never returns a token. Adding or removing a server and switching its tools on stay in Settings > Agents.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "mcp-servers", "--json"],
  },
  {
    name: "sona_sync",
    title: "Read where Sona's cloud sync stands",
    description:
      "Cloud sync on this Mac: whether it is on or paused, uploads and deletions waiting, the last error, the sync service and its endpoint, and each recent meeting's sync state. With meeting_id, that meeting's sync state and its shares (kind, expiry, whether revoked). With note_id instead, that note's shares the same way. Never a key, token or share link. Meetings kept on this Mac and personal documents are left out, and an id naming one answers not_found. A problem the running app has hit and not yet recorded shows only in its window.",
    inputSchema: { type: "object", properties: { meeting_id: MEETING_ID, note_id: NOTE_ID }, additionalProperties: false },
    argv: (input) => [
      "work",
      "sync",
      ...assigned("--meeting", text(input, "meeting_id")),
      ...assigned("--note", text(input, "note_id")),
      "--json",
    ],
  },
  {
    name: "sona_meeting_import",
    title: "Import a shared meeting into Sona",
    description:
      "Import a meeting someone shared as a .sona file, as the app's import does, and Sona's meeting list refreshes. The file opens with the key inside it; no sync account is needed. A meeting already in Sona is refused. dry_run:true shows the meeting the file carries (title, times, counts) and already_here, and imports nothing. It needs Settings > Agents > External access and External mutations, and Agents' changes set to Apply: with access or mutations off Sona refuses with consent_required, and while agents' changes wait for the user it refuses with invalid_request naming the setting.",
    mutates: "changes",
    optIn: true,
    inputSchema: {
      type: "object",
      properties: {
        path: { type: "string", description: "The .sona file's absolute path." },
        dry_run: DRY_RUN,
        operation_id: { ...OPERATION_ID, description: DOCUMENT_OPERATION },
      },
      required: ["path"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "meeting-import",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "path", true),
    ],
  },
  {
    name: "sona_automation_list",
    title: "List Sona automations",
    description: `List automations: each one's name, id, prompt, whether it is on, its trigger, conditions and allowed tools, its version, next run and last run. ${AGENT_LOOP_KIND}`,
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "automation-list", "--json"],
  },
  {
    name: "sona_automation_show",
    title: "Show a Sona automation",
    description: `Show one automation with its saved versions and its recent runs, newest first: each run's cause, status (queued, running, done, failed or skipped), times, output or error, and any tools it was refused. ${AGENT_LOOP_KIND}`,
    inputSchema: {
      type: "object",
      properties: { automation: AGENT_LOOP },
      required: ["automation"],
      additionalProperties: false,
    },
    argv: (input) => ["work", "automation-show", "--json", "--", text(input, "automation", true)],
  },
  {
    name: "sona_automation_save",
    title: "Save a Sona automation",
    description: `Create an automation, or change one: saving a name that exists changes that automation; automation renames another to name. A new automation needs prompt and a trigger, either schedule with first_run or on. Fields left out keep what the automation had; each save is kept as a new version. ${AGENT_LOOP_KIND} ${AGENT_LOOP_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        name: { type: "string", description: "The automation's name, 1 to 64 characters, unique ignoring case." },
        automation: { type: "string", description: "The automation to rename to name, by name or id." },
        prompt: { type: "string", description: "What the agent does when the automation runs, 1 to 4000 characters." },
        schedule: {
          type: "string",
          enum: ["hourly", "daily", "weekly", "monthly"],
          description: "Run on a schedule. Needs first_run; leave on out.",
        },
        first_run: {
          type: "string",
          description: "The first scheduled run, YYYY-MM-DD HH:MM in timezone. It sets the time of day, and the day of month for monthly, and must not be in the past.",
        },
        timezone: {
          type: "string",
          description: "The schedule's IANA time zone, such as America/Los_Angeles. Left out, this Mac's.",
        },
        days: {
          type: "array",
          items: { type: "string" },
          description: "The weekdays a weekly schedule runs on: mon, tue, wed, thu, fri, sat, sun.",
        },
        on: {
          type: "string",
          enum: [
            "task-created",
            "status-changed",
            "label-added",
            "assigned",
            "comment-added",
            "project-status-changed",
            "meeting-ended",
            "initiative-status",
            "cycle-started",
            "cycle-ended",
            "milestone-done",
            "project-update",
          ],
          description: "Run when this happens instead of on a schedule. assigned is a task getting an owner or a delegate; meeting-ended fires once per meeting, when its notes are ready; cycle-started and cycle-ended fire once per cycle, on its first or last day; project-update is a posted project update.",
        },
        to: {
          type: "string",
          description: "With status-changed, only a change to this task status; with project-status-changed, to this project status; with initiative-status, to this initiative status (planned, active or completed). Left out, any change.",
        },
        label: {
          type: "string",
          description: "With label-added, only this label, by name or id. Left out, any label.",
        },
        if_label: {
          type: "array",
          items: { type: "string" },
          description: "Run only for tasks with one of these labels. Task events only. An empty list clears it.",
        },
        if_project: {
          type: "array",
          items: { type: "string" },
          description: "Run only for tasks in, or projects, milestones and project updates of, one of these projects. Task and project events only. An empty list clears it.",
        },
        if_status: {
          type: "array",
          items: { type: "string" },
          description: "Run only for tasks in one of these statuses. Task events only. An empty list clears it. At most 8 conditions across the three lists.",
        },
        tools: {
          type: "array",
          items: { type: "string" },
          description: "The Sona tool names the agent may use on a run, such as sona_search or sona_meeting; sona_work_create and sona_work_update let it propose new tasks and changes into Triage, and sona_scratchpad_update_body, sona_project_save and sona_project_update_save let it propose note additions, project descriptions and project updates, never applied by the run. Sona refuses names it does not offer. An empty list clears it.",
        },
        reasoning: {
          type: "string",
          enum: ["default", "low", "medium", "high"],
          description: "How hard the agent thinks on a run; default leaves it to the model.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["name"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "automation-save",
      ...assigned("--automation", text(input, "automation")),
      ...assigned("--prompt", text(input, "prompt")),
      ...assigned("--schedule", text(input, "schedule")),
      ...assigned("--first-run", text(input, "first_run")),
      ...assigned("--timezone", text(input, "timezone")),
      ...joined("--days", input, "days"),
      ...assigned("--on", text(input, "on")),
      ...assigned("--to", text(input, "to")),
      ...assigned("--label", text(input, "label")),
      ...joined("--if-label", input, "if_label"),
      ...joined("--if-project", input, "if_project"),
      ...joined("--if-status", input, "if_status"),
      ...joined("--tools", input, "tools"),
      ...assigned("--reasoning", text(input, "reasoning")),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "name", true),
    ],
  },
  onAgentLoop(
    "run",
    "Run a Sona automation now",
    "Queue a run of an automation now and get back the queued run; the running Sona app starts it within seconds. Follow it with sona_automation_show. A run is skipped, with the reason, while External access or External mutations is off.",
    { mutates: "changes", optIn: true },
  ),
  onAgentLoop("enable", "Turn a Sona automation on", "Turn an automation on, so its trigger runs it again.", {
    mutates: "changes",
  }),
  onAgentLoop("disable", "Turn a Sona automation off", "Turn an automation off: its trigger stops running it until it is turned on.", {
    mutates: "changes",
  }),
  {
    name: "sona_guidance",
    title: "Read Sona's standing guidance",
    description:
      "Read the standing guidance: the personal instructions that every Sona agent and Talk to Sona answer follows, such as how to title a task or the shape of an update, with its earlier versions. Empty when none is saved.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "guidance", "--json"],
  },
  {
    name: "sona_guidance_save",
    title: "Save Sona's standing guidance",
    description: `Save the standing guidance that every Sona agent and Talk to Sona answer follows from now on. It replaces the current text as a new version; saving the same text again changes nothing; an empty text clears it. The text is limited to 2000 characters. ${GUIDANCE_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        text: {
          type: "string",
          description: "The whole guidance, replacing the current one. Empty clears it.",
        },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["text"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "guidance-save",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      guidanceText(input),
    ],
  },
  {
    name: "sona_automation_restore_version",
    title: "Restore a Sona automation version",
    description: `Bring back an earlier version of an automation: its name, prompt, trigger, conditions and tools. Restoring saves a new version with the old content. ${AGENT_LOOP_KIND} ${AGENT_LOOP_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        automation: AGENT_LOOP,
        version: { type: "integer", minimum: 1, description: "The version number, from sona_automation_show." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["automation", "version"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "automation-restore-version",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "automation", true),
      requiredCount(input, "version"),
    ],
  },
  {
    name: "sona_automation_copy",
    title: "Copy a Sona automation",
    description: `Copy an automation with its prompt, trigger, conditions, tools and reasoning under a new name. The copy starts turned off, so one event never runs both; turn it on with sona_automation_enable. ${AGENT_LOOP_KIND} ${AGENT_LOOP_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        automation: AGENT_LOOP,
        name: { type: "string", description: "The copy's name. Left out, \"Copy of\" and the original's name." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["automation"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "automation-copy",
      ...assigned("--name", text(input, "name")),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "automation", true),
    ],
  },
  {
    name: "sona_doc_proposal_list",
    title: "List proposed note and project edits",
    description:
      "List what automations proposed and the user has not decided: additions to the end of a note, new project descriptions and drafted project updates, oldest first. Each has an id, kind, target, the automation that proposed it, and the text. Only the user accepts or declines them, in Sona's Triage. Requires Settings > Agents > External access.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "doc-proposals", "--json"],
  },
  {
    name: "sona_triage_rule_list",
    title: "List Sona triage rules",
    description: `List triage routing rules (words, a meeting title or a folder that sends new tasks to a project, a label or an owner) and auto_apply, the fields Sona fills by itself when every similar task agrees. Change auto_apply with sona_setting triage-auto-apply. ${TRIAGE_AUTO_KIND}`,
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "triage-rules", "--json"],
  },
  {
    name: "sona_triage_rule_save",
    title: "Save a Sona triage rule",
    description: `Create a triage rule, or change one by rule id. A rule needs at least one of project, label or owner. ${TRIAGE_AUTO_KIND} ${TRIAGE_AUTO_WRITES}`,
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        value: { type: "string", description: "What to look for: words, a meeting title, or a folder name." },
        match: {
          type: "string",
          enum: ["words", "meeting", "folder"],
          description: "Where to look: the task's title and details, the title of the meeting it came from, or that meeting's folder. Left out, words.",
        },
        rule: { type: "string", description: "The rule to change, by id from sona_triage_rule_list. Left out, a new rule." },
        project: { type: "string", description: "The project matching tasks go to, by name or id." },
        label: { type: "string", description: "The label matching tasks get, by name or id." },
        owner: { type: "string", description: "Who matching tasks go to: me or a person." },
        dry_run: DRY_RUN,
        operation_id: OPERATION_ID,
      },
      required: ["value"],
      additionalProperties: false,
    },
    argv: (input, agent) => [
      "work",
      "triage-rule-save",
      ...assigned("--match", text(input, "match")),
      ...assigned("--rule", text(input, "rule")),
      ...assigned("--project", text(input, "project")),
      ...assigned("--label", text(input, "label")),
      ...assigned("--owner", text(input, "owner")),
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      ...writing(input, agent),
      "--json",
      "--",
      text(input, "value", true),
    ],
  },
  triageById(
    "sona_triage_rule_delete",
    "triage-rule-delete",
    "Delete a Sona triage rule",
    "Delete a triage rule, by id from sona_triage_rule_list. Tasks it already sorted keep their fields.",
    "destroys",
  ),
  {
    name: "sona_triage_applied",
    title: "List fields Sona filled in Triage",
    description: `List the tasks in Triage where Sona filled a project, label or owner by itself, with each change's id, field, value and reason. ${TRIAGE_AUTO_KIND}`,
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["work", "triage-applied", "--json"],
  },
  triageById(
    "sona_triage_undo",
    "triage-undo",
    "Undo a field Sona filled in Triage",
    "Put a field back as it was before Sona filled it, by change id from sona_triage_applied, and set the suggestion behind it aside so it is not filled again.",
    "changes",
  ),
  triageById(
    "sona_housekeeping_undo",
    "housekeeping-undo",
    "Undo what Sona closed or archived by itself",
    "Put back the tasks, projects and cycles Sona closed or archived by itself, by the id of its housekeeping notice from sona_work_inbox: a day of housekeeping, or the sub-tasks it canceled with their parent. Work changed since stays as it is, and housekeeping leaves what was put back alone.",
    "changes",
  ),
  sharePage(false),
  sharePage(true),
  {
    name: "sona_shares",
    title: "List shared meeting pages",
    description:
      "Every meeting page the user has shared to the site: title, link (null once removed or expired), what it contains, when it was shared, when it expires and its state (publishing, live, failed, removing, removed, expired). Requires Settings > Agents > External access.",
    inputSchema: { type: "object", properties: {}, additionalProperties: false },
    argv: () => ["shares", "--json"],
  },
  {
    name: "sona_unshare",
    title: "Take a shared meeting page down",
    description:
      "Remove one shared page from the site and delete its files; the link stops working within about a minute. People who already opened it may have kept a copy. dry_run:true shows what would be removed without removing it. Requires Settings > Agents > External access and External mutations.",
    mutates: "destroys",
    inputSchema: {
      type: "object",
      properties: {
        share: {
          type: "string",
          description: "The share's slug or its full link, from sona_shares.",
        },
        dry_run: DRY_RUN,
      },
      required: ["share"],
      additionalProperties: false,
    },
    argv: (input) => [
      "unshare",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      "--json",
      "--",
      text(input, "share", true),
    ],
  },
  onAgentLoop(
    "delete",
    "Delete a Sona automation",
    "Delete an automation for good, with its versions and runs.",
    { mutates: "destroys", optIn: true },
  ),
  {
    name: "sona_agent_brief",
    title: "Read Sona's living Daily Agent Brief",
    description:
      "Return today's curated ~2 KB Markdown snapshot of active projects, focus tasks, daily theme, open loops by person, recent meetings, running agents, and pinned corrections, plus a spoken commute script. Call this first at session start. Pass write:true to refresh ~/.sona/agent-brief.md; pass correct to save a persistent correction.",
    inputSchema: {
      type: "object",
      properties: {
        write: {
          type: "boolean",
          description: "Write the refreshed Markdown brief to ~/.sona/agent-brief.md.",
        },
        correct: {
          type: "string",
          description: "Optional persistent correction or directive remembered on every future brief refresh.",
        },
        kind: {
          type: "string",
          enum: ["correction", "priority", "style"],
          description: "Kind of pinned note when passing correct.",
        },
      },
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "agent-brief",
      "--json",
      ...(flag(input, "write") ? ["--write"] : []),
      ...optional("--correct", text(input, "correct")),
      ...optional("--kind", text(input, "kind")),
    ],
  },
  {
    name: "sona_work_reconcile",
    title: "Scan git, PRs, Gmail, and iMessage for loop closure",
    description:
      "Check open tasks and waiting-on loops against project git repos/GitHub PRs (S-N handles), recent Gmail threads, and local iMessage replies. Defaults to dry-run preview; pass apply:true to apply detected transitions and attach evidence comments.",
    inputSchema: {
      type: "object",
      properties: {
        apply: {
          type: "boolean",
          description: "Apply detected transitions instead of previewing only.",
        },
        repo: {
          type: "string",
          description: "Optional local git repository path to scan in addition to project-bound repos.",
        },
        channels: {
          type: "array",
          items: { type: "string" },
          description: "Subset of channels to scan: git, gmail, imessage.",
        },
      },
      additionalProperties: false,
    },
    argv: (input) => {
      const ch = input.channels !== undefined ? strings(input, "channels") : [];
      return [
        "work",
        "reconcile",
        "--json",
        ...(flag(input, "apply") ? ["--apply"] : []),
        ...optional("--repo", text(input, "repo")),
        ...(ch.length > 0 ? ["--channels", ch.join(",")] : []),
      ];
    },
  },
  {
    name: "sona_work_review",
    title: "Meeting-grounded PR & diff review",
    description:
      "Inspect a local git diff or GitHub PR against a task's exact linked meeting quotes, decisions, and sub-tasks. Separates core logic files from boilerplate/tests (Guided Review) and flags satisfied, partial, or missed promises.",
    inputSchema: {
      type: "object",
      properties: {
        task: {
          type: "string",
          description: "Task handle (e.g. S-12) or UUID.",
        },
        repo: {
          type: "string",
          description: "Optional git repo path (falls back to the task project's bound repo).",
        },
        base: {
          type: "string",
          description: "Optional base git ref (e.g. main) to diff against HEAD.",
        },
        pr: {
          type: "string",
          description: "Optional GitHub PR number or URL for gh pr diff.",
        },
        post_comment: {
          type: "boolean",
          description: "Post the review summary as a comment on the task.",
        },
      },
      required: ["task"],
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "review",
      "--json",
      ...optional("--repo", text(input, "repo")),
      ...optional("--base", text(input, "base")),
      ...optional("--pr", text(input, "pr")),
      ...(flag(input, "post_comment") ? ["--post-comment"] : []),
      "--",
      text(input, "task", true),
    ],
  },
  {
    name: "sona_work_signals",
    title: "Cluster recurring cross-meeting signals",
    description:
      "Aggregate recurring themes, objections, open questions, and commitments across retained meetings (excluding kept-local series) with occurrence counts and verbatim meeting links.",
    inputSchema: {
      type: "object",
      properties: {
        days: {
          type: "integer",
          minimum: 1,
          maximum: 365,
          description: "Lookback window in days (default 30).",
        },
        folder: {
          type: "string",
          description: "Optional meeting folder name or id to scope clustering.",
        },
      },
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "signals",
      "--json",
      ...optional("--days", count(input, "days")),
      ...optional("--folder", text(input, "folder")),
    ],
  },
  {
    name: "sona_work_theme",
    title: "Read or set today's Daily Theme shortlist",
    description:
      "Read or set today's Daily Theme ('what matters today') and return the highest-matching open tasks ranked across titles, projects, people, and details.",
    inputSchema: {
      type: "object",
      properties: {
        theme: {
          type: "string",
          description: "Optional theme text to save for the day; omit to read current theme.",
        },
        day: {
          type: "string",
          description: "Optional YYYY-MM-DD day; defaults to today.",
        },
      },
      additionalProperties: false,
    },
    argv: (input) => {
      const th = text(input, "theme");
      return [
        "work",
        "theme",
        "--json",
        ...optional("--day", text(input, "day")),
        ...(th !== null ? ["--", th] : []),
      ];
    },
  },
  {
    name: "sona_work_book_reflow",
    title: "Auto-reflow conflicted Sona calendar blocks",
    description:
      "Check future Sona-booked time blocks against the calendar and move any block now overlapped by a new meeting to the next free slot matching task estimate and work hours.",
    mutates: "changes",
    inputSchema: {
      type: "object",
      properties: {
        dry_run: {
          type: "boolean",
          description: "Return what would move and write nothing.",
        },
      },
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "book-reflow",
      ...(flag(input, "dry_run") ? ["--dry-run"] : []),
      "--json",
    ],
  },
  {
    name: "sona_work_automation_test",
    title: "Dry-run backtest a Sona automation",
    description:
      "Evaluate a saved automation read-only against the last N recent meetings to preview which meetings trigger it before turning it on.",
    inputSchema: {
      type: "object",
      properties: {
        automation: {
          type: "string",
          description: "Automation name or id.",
        },
        last: {
          type: "integer",
          minimum: 1,
          maximum: 20,
          description: "Number of recent meetings to backtest (default 5).",
        },
      },
      required: ["automation"],
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "automation-test",
      "--json",
      ...optional("--last", count(input, "last")),
      "--",
      text(input, "automation", true),
    ],
  },
  {
    name: "sona_work_schemas",
    title: "List Living Typed Object schemas",
    description:
      "List structured object tables (such as Investor, Customer Pilot, Vendor) with field definitions and record counts.",
    inputSchema: {
      type: "object",
      properties: {},
      additionalProperties: false,
    },
    argv: () => ["work", "schemas", "--json"],
  },
  {
    name: "sona_work_schema_records",
    title: "List records in a Living Typed Object table",
    description:
      "Return all rows and per-cell meeting quote provenance for a Living Typed Object schema by name or id.",
    inputSchema: {
      type: "object",
      properties: {
        object_type: {
          type: "string",
          description: "Object type name or id from sona_work_schemas.",
        },
      },
      required: ["object_type"],
      additionalProperties: false,
    },
    argv: (input) => [
      "work",
      "schema-records",
      "--json",
      "--",
      text(input, "object_type", true),
    ],
  },
];

/** The tools a server publishes for one `SONA_MCP_TOOLS` value: unset or
 * `core` for every tool not marked opt-in, `all` for every tool, or a
 * comma-separated list of tool names to publish beside the core ones. */
export function publishedTools(selection: string | undefined): readonly ToolDefinition[] {
  const asked = (selection ?? "")
    .split(",")
    .map((name) => name.trim())
    .filter((name) => name !== "" && name !== "core");
  if (asked.includes("all")) return TOOLS;
  const unknown = asked.filter((name) => !TOOLS.some((tool) => tool.name === name));
  if (unknown.length > 0) {
    throw new Error(
      `SONA_MCP_TOOLS names no tool ${unknown.join(", ")}. Use core, all, or tool names: ${TOOLS.filter((tool) => tool.optIn === true)
        .map((tool) => tool.name)
        .join(", ")}.`,
    );
  }
  return TOOLS.filter((tool) => tool.optIn !== true || asked.includes(tool.name));
}
