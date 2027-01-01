---
name: rimuru
description: Bind your agent session and coordinate nested child agents when working in a Rimuru terminal with the ru CLI.
---

# Rimuru agent skill

## Identify your role

Check the environment of your own Rimuru terminal. If `RIMURU_CHILD_AGENT=1`, you are a child agent delegated through `ru agent spawn`. Rimuru sets the same marker when it restores a child pane, including its fallback shell. Use the parent agent's first prompt to identify your assignment and teammates.

## Before your first task, bind your own session

If you are an agent running in a Rimuru pane, you must bind your own native harness session ID before starting the user's task. This applies to ordinary tasks and delegated work. If the user ran `!ru --skill` or supplied this output through another shell tool, act on these steps on your first turn after reading it.

1. Identify the native session ID of this exact conversation from your harness. Use `ru context` to identify your Rimuru pane. Do not use the Pane ID, session title, another agent's ID, or an ID inferred solely from which session is newest.
2. Use your shell tool to execute `ru agent bind-session <native-session-id>` in your own pane with the actual ID. Include `--harness opencode`, `--harness agy`, or `--harness codex` when you know which adapter applies. If the shell tool runs outside the pane, pass `--pane <pane-id>` for your own terminal.
3. Run `ru context session` (with the same `--pane` if needed) and verify that its `session_id` field contains your native session ID. If that exact ID is already bound, proceed. Repeat the binding if you switch conversations in the same pane.

If you cannot verify your native session ID yet, tell the user that the session is unbound, continue with the task, and bind it as soon as the harness exposes it. An ID printed in your response does not bind the session.

## Delegate work

Use `ru agent` to delegate work to interactive agents in background terminals. When the user asks you to coordinate a team, own the plan, assign work, relay messages between members, and report decisions and results to the user. If asked to delegate the implementation, assign the coding to a child and focus on coordination and acceptance.

### Start a team

1. Choose roles and divide the work. Give parallel tasks separate write scopes, or make the reviewer read-only and start its review after the coder delivers.
2. Spawn the requested members and save the Pane IDs printed by Rimuru. Use an interactive harness that reports readiness and turn status through OSC 7501. Pass its executable and arguments after `--`. Use `--cwd` if a member needs a specific working directory.
3. Send each member a tailored first prompt. Open every child's first prompt by asking it to run `ru --skill`, read the output, and follow the guide before starting work. Then introduce yourself and the member's role. List the team members, their responsibilities, and how they hand work back to you. Then give the task, scope, deliverables, and acceptance criteria. Include the files or revision to inspect when relevant.

Rimuru commands return compact JSON by default. Run `ru context` for the calling terminal's Pane, Tab, and Space IDs. Use `ru --pretty context pane` to print just your own terminal ID. Use `ru context session --pane PANE_ID` to read the native session ID reported by a particular pane. Use `ru tab ls --space SPACE_ID` to list a Space’s tabs and `ru pane ls --tab TAB_ID --include-agents` to list a tab’s panes and delegated descendants.

When called from a Rimuru terminal, `spawn` uses the inherited `RIMURU_PANE` as the parent. If your tool runs outside that context, pass `--parent` with the known parent ID. One child can use the same commands to start its own children when the assignment calls for it.

```sh
coder=$(ru --pretty agent spawn --name coder -- codex --no-daemon)
reviewer=$(ru --pretty agent spawn --name reviewer -- codex --no-daemon)
```

An example first message to the coder:

> Run `ru --skill` now and follow its startup steps. Execute `ru agent bind-session` with your own native session ID and verify the binding before starting this task.
>
> I am the coordinator. Our team has three members: I own the plan, decisions, and handoffs; you are the coder and own implementation and tests; reviewer will independently review what you deliver. Report questions, blockers, and results directly to me in this conversation. I will relay review findings.
>
> Implement the change described below. Stay within the assigned files and run the specified checks. When finished, report what changed, where the reviewer can find it, which checks passed, and any remaining issues.

Replace the example task with the actual requirements before sending it.

## Submit, wait, and collect results

```sh
ru agent send "$coder" "$coder_prompt"
ru agent wait "$coder" --timeout 120
ru --pretty agent read "$coder" --lines 200
```

`send` submits one prompt. `wait` blocks until the submitted turn settles. Read the terminal output to verify the result. A `done` status means the turn ended, so check the delivered changes and test results before accepting the work.

- For independent work, send the tasks to each child first, then run their waits in parallel.
- For dependent work, read the coder's result and send the reviewer the actual changes or revision to inspect. Read the review, relay required fixes to the coder, and ask for a follow-up review when needed.
- If a child is `blocked`, read its output and identify the question or approval it needs. Respond through `send` when you have the necessary information and authorization. Take decisions that belong to the user back to the main conversation.
- If a wait times out, inspect the child and wait again if the turn is still working. If it reports `error`, `exited`, or an unexpected process exit, read its output before deciding whether to retry or replace it. An unexpected exit ends the wait immediately with the exit code or signal. Avoid submitting the same prompt twice.

## Close the team

Read and retain the results you need before running `ru agent close ID` on each child you started. Closing a child also closes its descendants. Keep a child open while it is still needed for review, fixes, or follow-up. Once the work is accepted or cancelled, close the remaining children and report the outcome in the main conversation.
