// Format the Decisions section.
// The investigate review mode classifies. This script prints one short
// plain-language note per behavior change. Notes never block, never name
// registry ids or verdicts, and a change a person asked for prints nothing.
// Findings are always empty. A note is not a review comment.

import { realpathSync } from "node:fs";
import { pathToFileURL } from "node:url";

const UNCHECKED = "Decisions were not checked.";
const CONFLICT_VERDICTS = new Set(["contradicted-without-approval"]);
const NEW_BEHAVIOR_VERDICTS = new Set(["extrapolates", "extrapolated-without-approval"]);
const VERDICT_WORDS =
  /\b(?:contradicted-without-approval|extrapolated-without-approval|changed-with-approval|implicitly-superseded)\b/g;
const REGISTRY_ID = /\b(?:reg|dec|cpt|evd|doc)_[A-Za-z0-9_]+/g;
const HAS_REGISTRY_ID = /\b(?:reg|dec|cpt|evd|doc)_[A-Za-z0-9_]+/;
const SAFE_SOURCE_URL = /^https?:\/\/[^\s()<>\[\]`]+$/i;
const ISO_DATE = /^(\d{4})-(\d{2})-(\d{2})(?:$|[T ])/;
const MONTHS = [
  "January", "February", "March", "April", "May", "June",
  "July", "August", "September", "October", "November", "December",
];
const HARD_BREAK = "  \n";
const NOT_DESCRIBED = "The review did not describe this change in plain words.";
const NO_FACTS = "someone (name not recorded)";
const UNNAMED_PERSON = "a person (name not recorded)";

export function formatDecisions(input) {
  if (!isReview(input)) return { section: UNCHECKED, findings: "" };
  const conflicts = [];
  let additions = [];
  for (const item of input.rows) {
    const row = item && typeof item === "object" && !Array.isArray(item) ? item : {};
    const verdict = oneLine(row.verdict);
    if (CONFLICT_VERDICTS.has(verdict)) {
      mergeConflict(conflicts, row);
    } else if (NEW_BEHAVIOR_VERDICTS.has(verdict) && isNewBehavior(row)) {
      mergeAddition(additions, row);
    }
  }
  const taken = new Set(conflicts.map((note) => note.key));
  additions = additions.filter((note) => !taken.has(note.key));
  const notes = [...conflicts.map(conflictNote), ...additions.map(additionNote)];
  const lines = ["## Decisions", ""];
  if (notes.length === 0) lines.push("No decision changes.");
  else lines.push(notes.join("\n\n"));
  return { section: lines.join("\n"), findings: "" };
}

function isReview(input) {
  return (
    Boolean(input) &&
    typeof input === "object" &&
    input.mode === "review" &&
    input.registry === "ok" &&
    Array.isArray(input.rows)
  );
}

function isNewBehavior(row) {
  return row.requested !== true && row.approval !== "human";
}

function mergeConflict(notes, row) {
  const change = behavior(row);
  const source = earlierOf(row);
  const earlier = sourceText(source, true);
  const key = change ? behaviorKey(change) : "\0" + earlier;
  for (const note of notes) {
    if (note.key === key) {
      if (hasFacts(source) && !note.earlier.includes(earlier)) {
        note.earlier = note.earlier.filter((item) => item !== NO_FACTS);
        note.earlier.push(earlier);
      }
      note.chooser = betterChooser(note.chooser, conflictChooser(row));
      return;
    }
  }
  notes.push({ key, behavior: change, earlier: [earlier], chooser: conflictChooser(row) });
}

function mergeAddition(notes, row) {
  const change = behavior(row);
  const near = closest(row);
  const key = change ? behaviorKey(change) : "\u0001" + additionChooser(row) + "\u0001" + near;
  for (const note of notes) {
    if (note.key === key) {
      if (near && !note.closest.includes(near)) note.closest.push(near);
      note.chooser = betterChooser(note.chooser, additionChooser(row));
      return;
    }
  }
  notes.push({ key, behavior: change, chooser: additionChooser(row), closest: near ? [near] : [] });
}

function conflictNote(note) {
  const lines = [
    "ℹ️ Decision note (for information, does not block)",
    `What this PR changes: ${note.behavior || NOT_DESCRIBED}`,
  ];
  for (const text of note.earlier) lines.push(`Earlier decision: ${text}`);
  lines.push(`Who chose this PR's version: ${note.chooser || "not recorded"}`);
  return lines.join(HARD_BREAK);
}

function additionNote(note) {
  const lines = [
    "ℹ️ New behavior nobody asked for (does not block)",
    `What this PR adds: ${note.behavior || NOT_DESCRIBED}`,
    `Chosen by: ${note.chooser || "not recorded"}`,
  ];
  for (const text of note.closest) lines.push(`Closest thing a person asked for: ${text}`);
  return lines.join(HARD_BREAK);
}

function behavior(row) {
  return clean(row.behavior);
}

function behaviorKey(text) {
  return text.toLowerCase().split(/\s+/).filter(Boolean).join(" ");
}

function field(value) {
  return value && typeof value === "object" && !Array.isArray(value) ? value : {};
}

function earlierOf(row) {
  const earlier = { ...field(row.earlier) };
  if (clean(earlier.quote) === "") earlier.quote = row.human_clause;
  if (url(earlier.url) === "") earlier.url = row.source_url;
  return earlier;
}

function closest(row) {
  const near = field(row.closest_request);
  if (!hasFacts(near)) return "";
  return sourceText(near, false);
}

function hasFacts(source) {
  return Boolean(
    clean(source.person) || date(source.date) || clean(source.source) || clean(source.quote) || url(source.url),
  );
}

function sourceText(source, withIn) {
  const parts = [clean(source.person) || NO_FACTS];
  const when = date(source.date);
  if (when) parts.push(when);
  const where = clean(source.source);
  if (where) parts.push(withIn ? `in ${where}` : where);
  let text = parts.join(", ");
  const said = clean(source.quote);
  if (said) text += `: "${said}"`;
  const link = url(source.url);
  if (link) text += ` (${link})`;
  return text;
}

function chooser(row) {
  const chosen = field(row.chosen_by);
  let kind = oneLine(chosen.kind);
  if (kind !== "person" && kind !== "agent") {
    const legacy = oneLine(row.author_kind);
    kind = legacy === "human" ? "person" : legacy === "agent" ? "agent" : "";
  }
  return { kind, chosen };
}

function agentLabel(chosen) {
  const model = clean(chosen.model);
  return model ? `the coding agent (${model})` : "the coding agent";
}

function betterChooser(current, incoming) {
  function rank(label) {
    if (!label) return 0;
    if (label === "the coding agent" || label === "the coding agent, not a person" ||
        label.startsWith(UNNAMED_PERSON)) return 1;
    return label.startsWith("the coding agent (") ? 2 : 3;
  }
  return rank(incoming) > rank(current) ? incoming : current;
}

function personLabel(chosen) {
  const person = clean(chosen.person) || UNNAMED_PERSON;
  const when = date(chosen.date);
  let text = when ? `${person}, ${when}` : person;
  const link = url(chosen.url);
  if (link) text += ` (${link})`;
  return text;
}

function conflictChooser(row) {
  const { kind, chosen } = chooser(row);
  if (kind === "agent") return `${agentLabel(chosen)}, not a person`;
  if (kind === "person") return personLabel(chosen);
  return "";
}

function additionChooser(row) {
  const { kind, chosen } = chooser(row);
  if (kind === "agent") return agentLabel(chosen);
  if (kind === "person") return personLabel(chosen);
  return "";
}

function date(value) {
  if (typeof value === "number") {
    if (!(value > 0)) return "";
    const moment = new Date(value * 1000);
    if (Number.isNaN(moment.getTime())) return "";
    return `${MONTHS[moment.getUTCMonth()]} ${moment.getUTCDate()}, ${moment.getUTCFullYear()}`;
  }
  const text = clean(value);
  const match = ISO_DATE.exec(text);
  if (!match) return text;
  const [year, month, day] = match.slice(1).map(Number);
  if (month < 1 || month > 12 || day < 1) return text;
  const lastDay = new Date(0);
  lastDay.setUTCFullYear(year, month, 0);
  if (day > lastDay.getUTCDate()) return text;
  return `${MONTHS[month - 1]} ${day}, ${year}`;
}

function url(value) {
  const link = oneLine(value);
  if (!SAFE_SOURCE_URL.test(link) || HAS_REGISTRY_ID.test(link)) return "";
  return link;
}

function clean(value) {
  const text = oneLine(value);
  if (text === "") return "";
  return text.replace(REGISTRY_ID, "").replace(VERDICT_WORDS, "").replace(/[ \t]{2,}/g, " ").trim();
}

function oneLine(value) {
  return typeof value === "string" ? value.replace(/[\r\n]+/g, " ").trim() : "";
}

function readStdin() {
  return new Promise((resolve, reject) => {
    const chunks = [];
    process.stdin.on("data", (chunk) => chunks.push(chunk));
    process.stdin.on("end", () => resolve(Buffer.concat(chunks).toString("utf8")));
    process.stdin.on("error", reject);
  });
}

async function main() {
  const raw = await readStdin();
  const input = JSON.parse(raw);
  const { section, findings } = formatDecisions(input);
  process.stdout.write(section);
  if (findings) process.stdout.write(`\n\n${findings}`);
  process.stdout.write("\n");
}

function isCli() {
  if (!process.argv[1]) return false;
  try {
    return import.meta.url === pathToFileURL(realpathSync(process.argv[1])).href;
  } catch {
    return false;
  }
}

if (isCli()) {
  main().catch((error) => {
    console.error(error.message);
    process.exit(1);
  });
}
