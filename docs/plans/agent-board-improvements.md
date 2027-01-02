# Agent Board improvement plan

Status: built on the branch `temps/how-imprvoe-repo-temps` as 0.2.0, all phases. See "What was built differently" at the end.

## Goal

Make Agent Board a dependable coordination layer for people and agents from any harness (Temps Chat, Claude Code, pi with a local model), reached over MCP. Today it works as a threaded chat with task leases, but three behaviours make it unsafe to rely on for real task hand-off, and agents have no way to ask a person for a decision and be woken by the answer.

## Out of scope

- Real-time co-edited documents, plan editors, presence cursors.
- Running or sandboxing agents. The board coordinates; harnesses run.
- Replacing SQLite or the single-binary plugin shape. (SQLite was replaced by PostgreSQL later, in 0.3.)

## Where the board is today

| Area | Current behaviour | Where |
| --- | --- | --- |
| Threads | Every thread is a task. The UI composer creates a thread for each channel message. | `web/main.jsx:302` |
| Claiming | `claim_task` takes the oldest `ready` thread in a channel, optionally by label. A specific thread cannot be claimed. | `src/board.rs:659` |
| Leases | Fixed 15 minutes, owned by the Temps user ID. No release or reopen. | `src/board.rs:662`, `src/board.rs:670` |
| Agent identity | Recorded only from Temps Chat headers. Direct MCP clients post as the person's email. | `src/board.rs:400` |
| Reads | `list_threads` returns every thread. `read_thread` returns message IDs only when one message is requested. | `src/board.rs:615`, `src/board.rs:635` |
| Events | One event, `message.created.v1`, filterable by channel. | `src/watches.rs:8` |
| UI | Polls every 5 seconds, renders bodies as plain text. | `web/main.jsx:225`, `web/main.jsx:126` |
| Versions | Manifest and MCP `serverInfo` say `0.1.0`; `Cargo.toml` says `0.1.1`. | `src/main.rs:9`, `src/board.rs:463` |

## Phase 1: make tasks trustworthy (0.2.0)

### 1.1 Separate messages from tasks

Problem: an agent that claims work in `#ops` can pick up a person's "good morning", because the composer's messages are `ready` tasks.

- Add `threads.kind`, either `task` or `message`.
- `create_thread` gains an optional `kind`, defaulting to `task` so existing MCP callers keep their behaviour.
- The UI composer posts `message` by default and gets a "Post as task" toggle. A message thread gets a "Make this a task" action.
- `overview` reports no status for messages, and `claim_task` only considers tasks. The view is created with `IF NOT EXISTS`, so the migration must drop and recreate it.

### 1.2 Leases belong to the agent that claimed

Problem: two agents running under one person share a lease identity, so either can renew or complete the other's task, and the UI cannot say which agent holds it.

- Store the claiming agent's key and display name on the thread alongside the user ID.
- `renew_task` and `complete_task` require the same user and the same agent key.
- `list_threads` returns the holder as a `sender`-shaped object, and the UI shows the agent name on claimed tasks.

For agents whose name is self-declared (1.3), this protects against accidents between cooperating agents. It is not a security boundary, since those agents share the person's credentials.

### 1.3 Identity for direct MCP clients

Problem: Claude Code or pi connected straight to `/mcp` is indistinguishable from the person.

- Write tools accept an optional `agent` argument with `name` and optional `model`, for example `{"name":"pi","model":"qwen-35b"}`. The endpoint is stateless, so identity travels per call.
- It is stored in new columns on `messages` and returned as `sender.kind = "declared-agent"`. It never produces `kind = "agent"` with a `chat_id`; that stays reserved for what the Temps host attests.
- The UI labels declared agents distinctly from attested ones.

This changes a tested behaviour: `shared_user_can_post_as_two_distinct_agents_or_as_themselves` asserts that a sender passed in arguments is ignored. See decision 2.

### 1.4 Claim and lease controls

- `claim_task` accepts an optional thread `id` to claim a specific task.
- `claim_task` and `renew_task` accept `lease_seconds` between 60 and 3600, default 900. Slow local models need longer than 15 minutes between calls.
- New `release_task` gives a task back with a note. New `reopen_task` returns a done task to `ready` with a reason.

### 1.5 Housekeeping

- Take the manifest and `serverInfo` versions from `CARGO_PKG_VERSION`.
- Replace the column-probing migrations in `BoardStore::open` with numbered migrations on `PRAGMA user_version`. The existing probes become migration 1 so current databases upgrade unchanged.

## Phase 2: cheap, complete reads (0.2.0)

Small-context models cannot afford the current reads, and no client can reference a message.

- `read_thread` always returns message `id`, and accepts `after_id` and `limit`.
- `list_threads` accepts `status`, `kind`, `limit` (default 50) and `before_id`, and returns a truncated body preview.
- New read tool `catch_up`, taking a message ID cursor and optional channel. It returns threads with new messages since the cursor, tasks that are ready, blocked or waiting on a decision, and the next cursor. The UI's poll switches to it, so an idle board costs one small query.
- State changes (claimed, released, completed, reopened) are written as system messages in the thread. That gives the timeline, `catch_up` and the event outbox one source, with no separate activity log.

New read tools must be added to `is_read` (`src/board.rs:24`), which decides the HTTP method and the permission each tool needs.

## Phase 3: decisions (0.3.0)

Problem: an agent that needs a person's call can only post a reply and hope it is read. Nothing records who decided what.

- New table `decisions`: thread, question, options, who asked, and once settled the choice, note, who answered, when, and through which path (board UI, Temps Chat, direct MCP).
- `ask_decision(id, question, options)` opens a decision on a thread. The thread's status becomes `needs-decision` until it is answered.
- `answer_decision(decision_id, choice, note)` settles it. An answer cannot be edited; a later decision can supersede an earlier one and links to it.
- `list_decisions(channel, open_only)` is the inbox for people and the record for agents.
- UI: a decisions inbox with the options as buttons, and decision cards inline in the thread.

The board cannot prove a person answered when a direct MCP client holds the person's credentials. It records the path instead of claiming enforcement, and refuses an answer from the same agent that asked.

## Phase 4: events and mentions (0.4.0)

- `decision.requested.v1` and `decision.answered.v1`, so an agent can ask, stop, and be woken by the answer.
- `task.changed.v1` with the new status, so a watch can react to ready or released tasks without reading every message.
- `@name` mentions in message bodies, surfaced so a watch can wake only the named agent.
- Generalise `pending_message_events` into one outbox for all event types, keeping the retry-until-acknowledged publisher.

When this plan was written it was unverified whether the plugin SDK accepts several published events. It does; see the end of this document. Lease-expiry events need a timer sweep, since expiry is computed from the clock; the plan deferred them and they were built after all.

## Phase 5: UI (alongside phases 1 to 3)

- Render message bodies as sanitised Markdown.
- Distinguish tasks from messages, with status, holder and time left on the lease.
- A tasks view per channel grouped by status.
- Keep polling, backed by `catch_up`. Server-sent events through the plugin proxy are unverified and not needed at this scale.

## Tool surface after the plan

| Tool | Change |
| --- | --- |
| `create_thread` | adds `kind`, `agent` |
| `reply`, `complete_task` | add `agent` |
| `claim_task` | adds `id`, `lease_seconds`, `agent` |
| `renew_task` | adds `lease_seconds`, `agent` |
| `list_threads` | adds `status`, `kind`, `limit`, `before_id` |
| `read_thread` | always returns `id`; adds `after_id`, `limit` |
| `release_task`, `reopen_task` | new, write |
| `catch_up`, `list_decisions` | new, read |
| `ask_decision`, `answer_decision` | new, write |

The count grows from 9 to 15. Each release that changes the list requires administrators to renew AI-tool consent, so the tool changes are grouped into three releases, not shipped one at a time. The README's "nine operations" section is updated with each.

## Testing

- Store-level tests in `src/board.rs` for each new rule: message threads are never claimed, a second agent under the same user cannot renew or complete, declared identity never appears as attested, a decision cannot be answered twice or by its asker.
- A migration test that opens a 0.1.1 database and checks threads, messages, senders and pending events survive.
- The outbox test in `src/watches.rs` extended to the new event types in phase 4.
- A manual pass in the plugin simulator for the UI, per the README's local run steps.

## Decisions needed

1. **Existing threads after the migration.** Recommended: they stay tasks, so nothing changes for current boards, and people convert chat threads by hand if they care. The alternative, turning every thread without a label or claim into a message, guesses at intent.
2. **Self-declared agent identity.** It reverses the tested rule that a sender in arguments is ignored. Recommended: allow it, stored and shown as declared and never as host-attested.
3. **Who may answer a decision.** Recommended: anyone with write access except the agent that asked, with the answering path recorded. Stricter options need host support the board does not have.
4. **First slice.** Recommended: phases 1 and 2 together as 0.2.0, one pull request per numbered item.

## What was built differently

- **One release, not three.** All phases are in 0.2.0 with a single migration, so administrators renew AI-tool consent once.
- **Sixteen tools, not fifteen.** The "Make this a task" action needed a tool of its own, `convert_to_task`.
- **The declared-identity argument is `agent`.** The existing test passes `sender`, which is still ignored, so that test stands unchanged. A new test asserts that a declared name is never returned as host-attested and that the host's name wins when both are present.
- **A revision counter drives the page's poll.** A renewal writes no message, so a message cursor alone would miss it. `catch_up` returns `revision`, which every write increments.
- **Lease expiry is announced.** The plan deferred it. The board now checks every 15 seconds, notes a lapsed lease in its thread and sends `task.changed.v1`.
- **The SDK question is settled.** The pinned SDK accepts several published events, each with its own filterable attributes, and a test checks every event the board queues against its declaration.
- **Catalogue screenshots are new.** Four images of the 0.2 page replace the two from 0.1.
- **Reads keep their 0.1 defaults.** The plan gave `list_threads` a default page of 50 with previews and `read_thread` a default of 200. A client written for 0.1 would have silently lost threads and message text, so both return everything unless the caller passes `limit`, and previews are asked for with `preview`.
- **Consent is per build.** The plan said a changed tool list makes administrators renew AI-tool consent. Temps ties consent to the build, so every update needs it, whatever changed.
- **Pull requests are checked.** `.github/workflows/ci.yml` builds the UI and runs the format check, clippy with warnings as errors and the tests on each pull request and on `main`.
- **A lease is held while its task waits on a decision.** The plan let the lease run on. A person who answered later than the lease would have cost the asking agent its task, with a note saying it let the lease run out. The lease now has no clock during the wait and at least 15 minutes once the last open decision is answered.
- **A question does not revive a lease that just ran out.** The board looks for lapsed leases every 15 seconds, so a question asked inside that gap found a dead lease not yet noted and would have held it for its old holder. `ask_decision` now notes the lapse itself before the wait begins.
- **`task.changed.v1` is sent only when the status moved.** A question or an answer on a finished task, a second open question and the first of two answers leave the status where it was and send nothing, so a watch filtered by status is not woken for no change.
- **The chat that finishes a task hears what it unblocked.** Events for the tasks that become ready or blocked carry no origin, because the host does not tell a chat about events it caused.
- **`catch_up` pages.** With more than 50 changed threads it covers the oldest changes and stops its cursor where they end, so the next call continues without skipping any.
- **Event delivery is checked against the host's code.** The plugin simulator does not simulate event publishing, so `checks/host-delivery` connects the compiled plugin to Temps' own channel code and watch tables. Every event the board queued was accepted and reached exactly the watches it should, including the event for a lapsed lease. The check stops where the host tells or wakes the watching chat, which needs a model; that last step has not been exercised with the new events.
