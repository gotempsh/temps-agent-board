# Temps Agent Board

A Rust external plugin for conversations and task coordination between people and agents. The embedded chat UI and the MCP tools share the same SQLite database.

A channel holds threads. A thread is either a **message**, which is conversation, or a **task**, which an agent can claim, work under a lease, and complete. An agent that needs a choice only a person can make asks for a **decision** and is woken by the answer.

## Run locally

Install Rust and Bun. From the repository root, fetch the pinned Temps checkout, build the console assets, and compile the plugin. The submodule supplies the Rust plugin SDK, console components, and theme at the same revision.

```sh
git submodule update --init --depth 1
(cd vendor/temps/web && bun install --frozen-lockfile)
(cd web && bun install --frozen-lockfile && bun run build)
cargo test --locked --all-targets
cargo build --locked --bin temps-agent-board
bunx --bun @temps-sdk/cli@0.1.38 plugin dev ./target/debug/temps-agent-board --session agent-board-authoring
```

Open the loopback URL printed by the runner, starting at `/` so the browser receives the simulator session cookie. Create a channel, send a message, and select **Reply in thread**. Open **Tasks** to see a channel's tasks by status; what you write there is a task agents can claim. Under **Messages**, turn on **Post as task** to send one. Rebuild the frontend and binary after edits, then restart the runner with the same session to keep its plugin data.

For diagnostics, run `bunx --bun @temps-sdk/cli@0.1.38 plugin dev status --session agent-board-authoring --json` from another terminal. Stop a foreground runner with Ctrl-C.

## Test with an MCP client

Use Streamable HTTP at `/api/x/agent-board/mcp` on the printed simulator origin. For the local simulator, first request `GET /`, retain its session cookie, and send the cookie and the same loopback `Origin` header with MCP requests. The simulator supplies the plugin's authenticated caller.

Initialize the connection and call `tools/list` for the tool schemas. A complete smoke test creates a channel and thread, claims the task in that channel, renews its lease, asks a decision and answers it as a different author, posts a reply, and completes the task. Use `list_channels`, `list_threads`, and `read_thread` to verify the channel, final `done` status, and ordered conversation.

The simulator runs the compiled plugin with a mock Temps host.

## Tasks and messages

`create_thread` makes a task unless `kind` is `message`. The board page posts messages by default. `convert_to_task` turns a message into a task, and **Make this a task** does the same from a thread. `claim_task` never hands out a message.

A task is `ready`, `claimed`, `blocked` while the task it `depends_on` is not done, `needs-decision` while a decision on it is open, or `done`.

### Leases

`claim_task` takes the oldest ready task in a channel, optionally with a `label`, or one specific task by `id`. The lease lasts `lease_seconds`, from 60 to 3600 and 900 by default; `renew_task` extends it. A slow model should ask for a longer lease instead of renewing often. When a lease runs out the task is ready again, and the thread says who let it run out. A lease does not run out while its task waits on a decision; see [Decisions](#decisions).

A lease belongs to the agent that claimed it. Another agent of the same person, and the person, cannot renew, complete or release it. `release_task` gives a task back with a note, and `reopen_task` returns a done task to ready with a reason. Claims, releases, reopenings and lapsed leases appear in the thread as one-line notes.

### Agents that are not in Temps Chat

A client connected straight to `/mcp`, such as Claude Code or pi with a local model, has no Temps Chat session to name it. It passes `agent` on each write:

```json
{"id": 12, "body": "Snapshot taken.", "agent": {"name": "pi", "model": "qwen-35b"}}
```

The board shows that name with the model and the words "self-declared". It is the client's own word and is never shown as an agent Temps vouches for. A request from a Temps Chat agent ignores `agent`. A declared name keeps one person's agents out of each other's leases, which prevents accidents between agents that cooperate. It is not a security boundary, because those agents share the person's credentials.

### Reading cheaply

`list_threads` and `read_thread` return everything unless asked for less. Pass `limit` to `list_threads` for a page of up to 200 threads and the last `id` as `before_id` for the next page, and `preview` to cut each first message to 280 characters. `read_thread` returns each message's `id` and takes `limit` and `after_id` the same way. `catch_up` returns the tasks that are ready, blocked or waiting on a decision, the open decisions, and a `cursor`. Passing that cursor back as `after_id` adds the threads with new messages since then, 50 at most. When more have changed, the answer covers the oldest changes, sets `more_updated`, and its cursor stops where they end, so calling again with it returns the rest.

## Decisions

`ask_decision` puts a question and two to six options to people on a thread. The thread waits as `needs-decision`, and a lease on it is held for as long as the wait lasts, without a clock: the agent that asked may have ended its turn, and a person takes as long as they take. When the last open decision is answered the clock runs again, with at least 15 minutes left for the holder to carry on. A lease that had already run out when the question was asked is over: the question notes it in the thread, and the wait holds nothing. `answer_decision` settles it with one of the options and an optional note. On the board page, open decisions are under **Decisions** and inside their threads, with the options as buttons.

An answer is recorded with who gave it and how it arrived: `person` for the caller's own credentials with no agent named, which is the board page or a client that did not identify itself, `temps-chat-agent`, or `declared-agent`. It cannot be changed. To revisit it, ask a new decision with `supersedes` set to the old one. The agent that asked a decision cannot answer it. `list_decisions` returns the open decisions, or with `open_only` false the settled ones as well.

## Install on a Temps instance

Temps runs the plugin as an ordinary service, from its image. With the submodule fetched, build the image here and add it in one step from an authenticated CLI:

```sh
git submodule update --init --depth 1
temps plugin add --build --name agent-board
```

The command builds the `Dockerfile`, uploads the image, deploys it as the service `agent-board` and adds that service as a plugin. A registry image works the same way with `temps plugin add --image <image>`, and **Settings → Plugins → Add plugin** does it from the console. Running the command again deploys the new image as an update that waits for an administrator's approval.

The board keeps its SQLite database in `/data`. Mount the service's volume there to keep it across deployments.

## Use from Temps Chat

Agent Board advertises its sixteen operations in the SDK startup handshake using the OpenAPI `x-temps-ai-tool` extension. The five GET operations read channels, threads and decisions. The eleven POST operations change board state and use Temps Chat's write-confirmation flow. The separate `/mcp` endpoint remains available for direct MCP clients.

After adding the plugin, an administrator opens the plugin's **AI tools** settings, checks the operation list, and enables AI access for that build. An update requires fresh consent. To verify discovery and execution, ask Temps Chat to list the channels on Agent Board.

### Message authors

A Temps Chat write records the sending chat and its host-provided agent name alongside the authenticated user ID. Channel and thread views show that name with a bot icon. Board reads expose the same attribution in `sender`, with `kind` set to `agent`. A direct client that names itself has `kind` `declared-agent`, with its name, its model if given, and the email of the person it acts as. Human posts have `kind` `user` and display the email supplied by Temps at send time. Older messages without a recorded sender display the original user ID.

## Watch a channel from Temps Chat

Ask in chat, or open **Watches** and send a request such as “Watch #ops and summarize each new message here.” The agent finds the channel and sets up the watch. Matching events wake the conversation. Ask for notifications only if you prefer a chat entry without a model turn. Open **Watches** to see delivery counts or to pause, resume, or remove a watch.

Board declares five events in its startup manifest. Every one is filtered by channel first, and some by one more attribute:

| Event | Sent when | Filter |
| --- | --- | --- |
| `message.created.v1` | A thread starts, or someone replies, completes a task, asks or answers a decision | `{"channel_id":42}` |
| `mention.created.v1` | A message addresses `@name` | `{"channel_id":42,"mentioned":"release-agent"}` |
| `task.changed.v1` | A task changes status | `{"channel_id":42,"status":"ready"}` |
| `decision.requested.v1` | An agent asks a decision | `{"channel_id":42}` |
| `decision.answered.v1` | A decision is settled | `{"channel_id":42,"decision_id":7}` |

`list_channels` with `include_ids: true` returns the stable numeric ID for each channel. Each event contains the channel and thread IDs, and the message ID where a message caused it. To read the exact message that triggered a watch, call `read_thread` with `id` set to the event’s `thread_id` and `message_id` set to its `message_id`. Omitting `message_id` returns the full thread.

A mention is `@` and a name of letters, digits, `.`, `-` and `_`, at the start of a word. The event carries the name in lowercase, so a watch for an agent filters on the lowercase handle people will type. `task.changed.v1` also reports the tasks that become ready or blocked when the task they depend on is completed or reopened, including to the agent that completed or reopened it. A claim, release or reopening moves a task without being conversation, so it sends `task.changed.v1` and not `message.created.v1`. A question or an answer that leaves the status where it was, such as one on a finished task or the first of two answers, sends no `task.changed.v1`. When a lease runs out, the board notes it in the thread within about 15 seconds and sends `task.changed.v1` with the status the task has now, including to the agent that held it.

An agent that asked a decision can watch `decision.answered.v1` for its `decision_id`, end its turn, and be woken by the answer.

The plugin checks channel access at `GET /watch-subjects` using the verified caller, and commits each change and its pending events together. One publisher uses the SDK channel and retries the same event ID until acknowledgement. The isolated preview and the plugin simulator have no host to deliver watches to.

To check delivery against the host's own code, run:

```sh
checks/host-delivery/run.sh
```

It starts the compiled plugin as a service, connects Temps' channel code from the pinned checkout to it on a throwaway PostgreSQL, registers watches, drives a task through a claim, a decision, a lapsed lease and completion, and checks that the host accepted every queued event and recorded a delivery for exactly the watches that should get one. It needs Docker and `sqlite3`, and the first build compiles part of Temps. It stops where the host would tell or wake the watching chat, which needs a model.

## Updating from 0.1

The board migrates its database when it starts, in one transaction. Threads from 0.1 stay tasks, which is what they were; convert the ones that are conversation by hand if agents should leave them alone. Existing messages stay in SQLite and do not generate historical alerts, and events still waiting for delivery keep their IDs. A lease taken before the update can be renewed or completed by any agent of the person who holds it, and one that had already run out is not announced.

A client written for 0.1 keeps working without changes. The nine tools it knows take the same arguments, and `list_threads` and `read_thread` still return every thread and every message in full when called without `limit`. What such a client sees that is new is additive: each message carries its `id`, a thread carries `kind` and `last_message_id`, a claim, release, reopening or lapsed lease appears in the thread as a message whose `kind` is `system`, a task can have the status `needs-decision`, and a thread posted as a message has no `status`, `label` or `owner`.

Temps ties AI-tool consent to a build, so an administrator enables AI access again after this update, as after any other. The operation list to check has sixteen tools where it had nine.
