---
name: linear
description: Conventions for creating and managing Linear tickets. Use when creating issues, tickets or tasks in Linear.
---

# Linear tickets

The repository's own instructions name the team, the project and the ticket
prefix. They also say which client to use. When they do not, use the `linear`
CLI. If a host turned Linear off for this session, do not work around it. Say so.

- **One session, one ticket.** When the session already has a ticket, a new ask
  in the session is work on that ticket. Do not file a sibling or branch for one.
  A second ticket is only for deferred work, after the human explicitly approves
  that ticket.
- Assign the ticket to the signed-in user. Do not pass `--assignee me`: the CLI
  can match "me" against the start of a display name and pick someone else.

  ```bash
  ASSIGNEE=$(linear api '{ viewer { email } }' | python3 -c 'import json,sys; print(json.load(sys.stdin)["data"]["viewer"]["email"])')
  linear issue create --assignee "$ASSIGNEE" --team <TEAM> --project "<project>" --title "<title>" --description "<what and why>"
  ```

- Always give a project. Ask the user when it is unclear. Projects belong to
  teams, so list only the started projects of the ticket's team. Another team's
  project makes the create fail.

  ```bash
  linear api '{ projects(filter: { state: { eq: "started" } }, first: 60) { nodes { name teams { nodes { key } } } } }'
  ```

- Check the ticket before you file it. Call the Kory Source `check_text_decisions`
  tool with `kind: "ticket"`, `ticket` set to the ticket it belongs to, and the
  title, a blank line and the body as `text`. A shared hook refuses
  `linear issue create`, and a create mutation through `linear api`, until that
  exact text has a clean check. Put a long body in a file first and pass
  `--description-file` in a separate command.
- The CLI reads `LINEAR_API_KEY` from the environment. An agent shell is not
  interactive, so a key exported only in an interactive shell profile is missing.
- Never put a key or a customer's data in a ticket.

## A number to measure later needs its own dated ticket

When you write down a number to measure again later, such as "baseline is X,
measure again 14 days after deploy", file a ticket with a due date in the same
action. A number with no scheduled check expires silently: nothing pages, no test
fails, and no ticket comes due. A session's own scheduler ends with the session,
so it is not a substitute.

The ticket carries the number and how it was derived, the measurement window, the
exact query or method to run again, and what a failure would mean.
