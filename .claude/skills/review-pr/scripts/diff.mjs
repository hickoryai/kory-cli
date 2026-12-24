// Freeze the snapshot /review-pr reviews.
// No argument: the current branch against its merge base.
// --pr: that pull request. --since: changes after a previously reviewed head.
// Prints JSON. Does not post to GitHub. Uses git and gh only.
import { execFile as nodeExecFile } from "node:child_process";
import { realpathSync } from "node:fs";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const SHA_RE = /^[0-9a-f]{40}$/i;
const LOCAL_DIFF_MAX = 2_000_000;
const BRANCH_RE = /^[A-Za-z0-9][A-Za-z0-9._/-]{0,200}$/;
const COMMAND_RE = /^\/review-pr(?:\s+([\s\S]+))?$/i;
const TARGET_RE = /^(\S+)(?:\s+"[^"\n]*")?$/;
const PR_URL_RE = /^https:\/\/github\.com\/([\w.-]+)\/([\w.-]+)\/pull\/(\d+)\/?$/i;
const PR_TOKEN_RE = /^(?:pr\s*#?|#|pull\/)?(\d+)$/i;
const REPO_RE = /^[\w.-]+\/[\w.-]+$/;

export function parseReviewPrCommand(text) {
  const match = COMMAND_RE.exec(String(text || "").trim());
  if (!match) return null;
  const rest = (match[1] || "").trim();
  if (!rest) return { number: null, repository: null };
  if (!TARGET_RE.test(rest)) return null;
  return parseReviewTarget(rest);
}

export function parseReviewTarget(token) {
  const raw = String(token || "").trim();
  if (!raw) return { number: null, repository: null };
  const pill = TARGET_RE.exec(raw);
  const body = pill ? pill[1] : raw;
  const url = PR_URL_RE.exec(body);
  if (url) {
    return {
      number: url[3],
      repository: `${url[1]}/${url[2]}`.toLowerCase(),
    };
  }
  const number = PR_TOKEN_RE.exec(body);
  if (!number) return null;
  return { number: number[1], repository: null };
}

export function reviewBaseBranch(name) {
  const raw = typeof name === "string" ? name.trim().replace(/^origin\//, "") : "";
  if (!BRANCH_RE.test(raw) || raw.includes("..") || raw.endsWith("/") || raw.endsWith(".")) return "main";
  return raw;
}

function run(execFile, cmd, args, cwd, timeout = 30_000) {
  return new Promise((resolve, reject) => {
    execFile(cmd, args, { cwd, timeout, maxBuffer: LOCAL_DIFF_MAX + 65_536 }, (err, stdout, stderr) => {
      if (err) {
        err.stderr = String(stderr || "");
        err.stdout = String(stdout || "");
        reject(err);
        return;
      }
      resolve(String(stdout ?? ""));
    });
  });
}

function gitTooLarge(err) {
  return err?.code === "ERR_CHILD_PROCESS_STDIO_MAXBUFFER" || /maxBuffer/i.test(String(err?.message || ""));
}

function fail(error) {
  return { ok: false, error };
}

function boundedDiff(diff, emptyError) {
  if (!String(diff || "").trim()) return fail(emptyError);
  if (diff.length > LOCAL_DIFF_MAX) return fail("This diff is too large to review.");
  return null;
}

export async function readLocalBranchDiff({ cwd, execFile = nodeExecFile, defaultBranch = "main" } = {}) {
  if (!cwd) return fail("This session has no checkout.");
  const branch = reviewBaseBranch(defaultBranch);
  let head;
  try {
    head = (await run(execFile, "git", ["-C", cwd, "rev-parse", "HEAD"], cwd)).trim().toLowerCase();
  } catch {
    return fail("Could not read this branch.");
  }
  if (!SHA_RE.test(head)) return fail("Could not read this branch.");
  let base;
  try {
    base = (await run(execFile, "git", ["-C", cwd, "merge-base", "HEAD", `origin/${branch}`], cwd)).trim().toLowerCase();
  } catch (err) {
    if (gitTooLarge(err)) return fail("This branch's diff is too large to review.");
    try {
      base = (await run(execFile, "git", ["-C", cwd, "merge-base", "HEAD", branch], cwd)).trim().toLowerCase();
    } catch {
      return fail("Could not find the merge base of this branch.");
    }
  }
  if (!SHA_RE.test(base)) return fail("Could not find the merge base of this branch.");
  let diff;
  try {
    diff = await run(execFile, "git", ["-C", cwd, "diff", "--no-ext-diff", "--no-color", base, head], cwd);
  } catch (err) {
    if (gitTooLarge(err)) return fail("This branch's diff is too large to review.");
    return fail("Could not read the diff of this branch.");
  }
  const tooBig = boundedDiff(diff, "This branch has no changes to review.");
  if (tooBig) return tooBig;
  return { ok: true, mode: "branch", repo: null, number: null, baseSha: base, headSha: head, diff };
}

// GitHub's compare starts at the merge base, so after a rebase it can leave out a file that
// only the reviewed head had. Compare the two commits themselves, in a repository that has both.
async function readExactDiff({ cwd, base, head, repository, execFile }) {
  const diff = (dir) =>
    run(execFile, "git", ["-C", dir, "diff", "--no-ext-diff", "--no-color", base, head], dir);
  try {
    return await diff(cwd);
  } catch (err) {
    if (!repository || gitTooLarge(err)) throw err;
  }
  // The checkout lacks a commit. Fetch both into a scratch repository and leave the checkout alone.
  const scratch = await mkdtemp(path.join(tmpdir(), "review-range-"));
  try {
    const url = `https://github.com/${repository}.git`;
    const helper = ["-c", "credential.helper=", "-c", "credential.helper=!gh auth git-credential"];
    await run(execFile, "git", ["init", "-q", "--bare", scratch], scratch);
    await run(
      execFile,
      "git",
      ["-C", scratch, ...helper, "fetch", "-q", "--no-tags", "--depth=1", url, base, head],
      scratch,
      120_000,
    );
    return await diff(scratch);
  } finally {
    await rm(scratch, { recursive: true, force: true });
  }
}

export async function readRangeDiff({ cwd, baseSha, headSha, execFile = nodeExecFile, repository = null, number = null } = {}) {
  const base = String(baseSha || "").toLowerCase();
  const head = String(headSha || "").toLowerCase();
  if (!SHA_RE.test(base) || !SHA_RE.test(head)) return fail("A range review needs two full shas.");
  if (!cwd && !repository) return fail("This session has no checkout.");
  let diff;
  try {
    diff = await readExactDiff({ cwd: cwd || process.cwd(), base, head, repository, execFile });
  } catch (err) {
    if (gitTooLarge(err)) return fail("This diff is too large to review.");
    return fail("Could not read the diff since the last reviewed head.");
  }
  const tooBig = boundedDiff(diff, "There are no changes since the last reviewed head.");
  if (tooBig) return tooBig;
  return { ok: true, mode: "since", repo: repository, number, baseSha: base, headSha: head, diff };
}

function prError(number, repository) {
  return fail(`Could not read pull request #${number} in ${repository}.`);
}

export async function readPullRequestSnapshot({
  number,
  repository,
  cwd,
  since = null,
  execFile = nodeExecFile,
} = {}) {
  const pr = String(number || "");
  if (!/^\d+$/.test(pr)) return fail("A pull request review needs a pull request number.");
  let repo = repository || "";
  const work = cwd || process.cwd();
  try {
    if (!repo) {
      repo = (await run(execFile, "gh", ["repo", "view", "--json", "nameWithOwner", "-q", ".nameWithOwner"], work)).trim();
    }
  } catch {
    return fail("This session has no GitHub repository.");
  }
  if (!REPO_RE.test(repo)) return fail("This session has no GitHub repository.");
  let view;
  try {
    view = JSON.parse(
      await run(
        execFile,
        "gh",
        ["pr", "view", pr, "--repo", repo, "--json", "number,headRefOid,baseRefOid"],
        work,
      ),
    );
  } catch {
    return prError(pr, repo);
  }
  const head = String(view?.headRefOid || "").toLowerCase();
  const base = String(view?.baseRefOid || "").toLowerCase();
  if (!SHA_RE.test(head) || !SHA_RE.test(base)) return prError(pr, repo);
  if (since) return readRangeDiff({ cwd: work, baseSha: since, headSha: head, execFile, repository: repo, number: pr });
  let diff;
  try {
    // Pin the diff to the shas just read. A pull-request-number diff follows
    // the live head, so a push between the two calls would name the old sha.
    diff = await run(
      execFile,
      "gh",
      ["api", "-H", "Accept: application/vnd.github.diff", `repos/${repo}/compare/${base}...${head}`],
      work,
    );
  } catch (err) {
    if (gitTooLarge(err)) return fail("This diff is too large to review.");
    return prError(pr, repo);
  }
  const tooBig = boundedDiff(diff, "This pull request has no changes to review.");
  if (tooBig) return tooBig;
  return { ok: true, mode: "pr", repo, number: pr, baseSha: base, headSha: head, diff };
}

export async function freezeReviewTarget({ pr = null, since = null, cwd, execFile, defaultBranch } = {}) {
  if (pr) {
    const target = typeof pr === "object" ? pr : parseReviewTarget(pr);
    if (!target?.number) return fail("A pull request review needs a pull request number or URL.");
    return readPullRequestSnapshot({
      number: target.number,
      repository: target.repository,
      cwd,
      since,
      execFile,
    });
  }
  if (since) {
    if (!cwd) return fail("This session has no checkout.");
    let head;
    try {
      head = (await run(execFile || nodeExecFile, "git", ["-C", cwd, "rev-parse", "HEAD"], cwd)).trim().toLowerCase();
    } catch {
      return fail("Could not read this branch.");
    }
    return readRangeDiff({ cwd, baseSha: since, headSha: head, execFile });
  }
  return readLocalBranchDiff({ cwd, execFile, defaultBranch });
}

function argValue(argv, flag) {
  const index = argv.indexOf(flag);
  if (index === -1) return null;
  return argv[index + 1] || "";
}

export async function main(argv = process.argv.slice(2), options = {}) {
  const cwd = argValue(argv, "--cwd") || options.cwd || process.cwd();
  const since = argValue(argv, "--since");
  const base = argValue(argv, "--base");
  if (base != null && reviewBaseBranch(base) !== base) return fail("Invalid review base branch.");
  const prFlag = argValue(argv, "--pr");
  if (prFlag != null && !parseReviewTarget(prFlag)?.number) {
    return fail("A pull request review needs a pull request number or URL.");
  }
  const positional = argv.filter((arg, index) => {
    if (arg.startsWith("--")) return false;
    const prev = argv[index - 1];
    return prev !== "--pr" && prev !== "--since" && prev !== "--cwd" && prev !== "--base";
  });
  const pr = prFlag || positional[0] || null;
  if (since != null && !SHA_RE.test(since)) return fail("A range review needs two full shas.");
  return freezeReviewTarget({
    pr,
    since: since || null,
    cwd,
    execFile: options.execFile,
    defaultBranch: base ?? options.defaultBranch,
  });
}

// A symlinked install runs this file by its link path. Compare real paths.
function realPath(file) {
  try {
    return realpathSync(file);
  } catch {
    return path.resolve(file);
  }
}

const isDirect = Boolean(process.argv[1]) && realPath(process.argv[1]) === realPath(fileURLToPath(import.meta.url));
if (isDirect) {
  main()
    .then((result) => {
      process.stdout.write(`${JSON.stringify(result)}\n`);
      if (!result.ok) process.exitCode = 1;
    })
    .catch(() => {
      process.stdout.write(`${JSON.stringify({ ok: false, error: "Could not read the diff." })}\n`);
      process.exitCode = 1;
    });
}
