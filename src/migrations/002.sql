-- Schema version 2. Applied once, in the transaction that opens the board.

-- A thread is a task agents can claim, or a plain message nobody claims.
-- Threads that predate this stay tasks, which is what they were.
ALTER TABLE threads ADD COLUMN kind TEXT NOT NULL DEFAULT 'task';
-- Who holds the lease within the owning user: `chat:{id}` for an agent the
-- Temps host names, `declared:{name}` for one that named itself, NULL for the
-- person. `holder` is the same author as it is shown.
ALTER TABLE threads ADD COLUMN owner_agent TEXT;
ALTER TABLE threads ADD COLUMN holder TEXT;
-- Whether the end of the current lease has been noted in the thread and told
-- to watchers. A lease that ran out before this version is left unannounced.
ALTER TABLE threads ADD COLUMN lapse_told INTEGER NOT NULL DEFAULT 0;
UPDATE threads SET lapse_told=1 WHERE expires IS NOT NULL AND expires<=unixepoch();

-- `message`, `system` (a state change such as a claim), `decision` (a
-- question put to people) or `answer` (its settlement).
ALTER TABLE messages ADD COLUMN kind TEXT NOT NULL DEFAULT 'message';
-- The identity a direct MCP client gave for itself. Never host-attested.
ALTER TABLE messages ADD COLUMN declared_agent TEXT;
ALTER TABLE messages ADD COLUMN declared_model TEXT;

-- The question is the body of `question_message`; whoever wrote that message
-- asked. A decision is settled once: `choice` is written a single time.
CREATE TABLE decisions (
  id INTEGER PRIMARY KEY,
  thread INTEGER NOT NULL REFERENCES threads(id),
  question_message INTEGER NOT NULL UNIQUE REFERENCES messages(id),
  options TEXT NOT NULL,
  asked_by INTEGER NOT NULL,
  asked_agent TEXT,
  supersedes INTEGER REFERENCES decisions(id),
  choice TEXT,
  note TEXT,
  answer_message INTEGER REFERENCES messages(id),
  answered_via TEXT
);
CREATE INDEX decision_thread ON decisions(thread);

-- A lease does not run out while its task waits on a decision: the holder
-- may have ended its turn until the answer, and a person takes as long as
-- they take. `held` is a lease that is running, or one that was when the
-- wait began (`lapse_told` marks a lease whose end was already announced).
-- `lease_expires` is absent during the wait, because no clock is running.
DROP VIEW IF EXISTS overview;
CREATE VIEW overview AS
SELECT t.id,t.channel,t.title,t.label,t.dependency,t.kind,
  CASE WHEN t.kind='task' AND (t.done OR t.held) THEN t.owner END AS owner,
  CASE WHEN t.kind='task' AND (t.done OR t.held) THEN t.holder END AS holder,
  CASE WHEN t.kind='task' AND NOT t.done AND NOT t.waiting AND t.expires>unixepoch() THEN t.expires END AS lease_expires,
  CASE WHEN t.kind<>'task' THEN NULL
       WHEN t.done THEN 'done'
       WHEN t.waiting THEN 'needs-decision'
       WHEN parent.done=0 THEN 'blocked'
       WHEN t.expires>unixepoch() THEN 'claimed' ELSE 'ready' END AS status,
  t.held
FROM (
  SELECT w.*, coalesce(w.expires>unixepoch() OR (w.waiting AND w.expires>0 AND w.lapse_told=0), 0) AS held
  FROM (
    SELECT threads.*, EXISTS(SELECT 1 FROM decisions d WHERE d.thread=threads.id AND d.choice IS NULL) AS waiting
    FROM threads
  ) w
) t LEFT JOIN threads parent ON t.dependency=parent.id;

-- Counts every write, so a client can ask whether anything changed.
CREATE TABLE board_state (id INTEGER PRIMARY KEY CHECK (id=1), revision INTEGER NOT NULL);
INSERT INTO board_state(id,revision) VALUES (1,0);

-- One outbox for every event type. Events still waiting for the host keep
-- their IDs, so a delivery the host already saw is recognised as a repeat.
CREATE TABLE pending_events (
  seq INTEGER PRIMARY KEY,
  event_id TEXT NOT NULL UNIQUE DEFAULT (lower(hex(randomblob(16)))),
  type TEXT NOT NULL,
  attributes TEXT NOT NULL,
  occurred_at_ms INTEGER NOT NULL DEFAULT (CAST(unixepoch('subsec') * 1000 AS INTEGER)),
  origin_chat_id TEXT
);
INSERT INTO pending_events(event_id,type,attributes,occurred_at_ms,origin_chat_id)
SELECT e.event_id,'message.created.v1',
  json_object('channel_id',c.id,'thread_id',m.thread,'message_id',m.id),
  e.occurred_at_ms,e.origin_chat_id
FROM pending_message_events e
JOIN messages m ON m.id=e.message_id
JOIN threads t ON t.id=m.thread
JOIN channels c ON c.name=t.channel
ORDER BY e.message_id;
DROP TABLE pending_message_events;
