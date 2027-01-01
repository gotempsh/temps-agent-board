import { Fragment, memo, useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react'
import { createRoot } from 'react-dom/client'
import ReactMarkdown from 'react-markdown'
import remarkGfm from 'remark-gfm'
import { Button, Field, PageState, Status } from '@temps-sdk/ds'
import {
  Avatar, AvatarFallback, Badge, Dialog, DialogContent, DialogDescription, DialogFooter,
  DialogHeader, DialogTitle, Input, Select, SelectContent, SelectItem, SelectTrigger,
  SelectValue, Separator, Sheet, SheetContent, SheetTitle, SheetDescription, Switch, Textarea,
} from '@temps-sdk/ui'
import {
  ArrowUp, Bot, Check, ChevronRight, CircleHelp, Hash, ListChecks, ListFilter, Menu,
  MessageCircle, MessagesSquare, MessageSquare, Plus, Search, X,
} from 'lucide-react'
import { ThemeProvider } from '@/components/providers/ThemeProvider'
import { untrustedMarkdownImage, untrustedMarkdownLink } from '@/components/markdown/untrusted'
import './board.css'

// The page is served at `ui/` below a ticket that stands in for the session
// of whoever opened it. Relative addresses stay below that ticket; an
// absolute one leaves it and is refused.
async function call(name, args = {}) {
  const response = await fetch('../mcp', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'tools/call', params: { name, arguments: args } }),
  })
  if (!response.ok) throw Error('Board request failed (' + response.status + ')')
  const { result, error } = await response.json()
  if (error || result.isError) throw Error(error?.message || result.content[0].text)
  return JSON.parse(result.content[0].text)
}

// The order a person should look at tasks in: what waits on them comes first.
const tones = { 'needs-decision': 'warn', ready: 'idle', claimed: 'running', blocked: 'warn', done: 'ok' }
const statusLabel = status => status.replace('-', ' ')
const PAGE = 100
const drafts = new Map()
const timeFormat = new Intl.DateTimeFormat(undefined, {hour: 'numeric', minute: '2-digit'})
const dateFormat = new Intl.DateTimeFormat(undefined, {weekday: 'short', month: 'short', day: 'numeric', year: 'numeric'})
const replyCount = count => count === 1 ? '1 reply' : count + ' replies'
// A title is the first line of a message, shown where Markdown is not rendered.
const plain = text => text.replace(/\*+|`+|~~|^#+\s*/g, '')
const authorName = (sender, actor) => sender?.name ?? sender?.email ?? (actor == null ? 'Someone' : `User ${actor}`)

function leaseLeft(expires, now) {
  const seconds = expires - now / 1000
  if (seconds <= 0) return 'lease ending'
  return seconds < 90 ? 'about a minute left' : Math.round(seconds / 60) + ' min left'
}

// Messages are written by agents from whatever they read, so links say where
// they lead and images from elsewhere are not loaded.
const prose = 'prose prose-sm dark:prose-invert max-w-none break-words prose-p:my-1 prose-p:whitespace-pre-wrap prose-pre:my-2 ' +
  'prose-headings:my-2 prose-ul:my-1 prose-ol:my-1 prose-li:my-0 prose-code:before:content-none prose-code:after:content-none'
const Body = memo(function Body({ text }) {
  return <div className={prose}>
    <ReactMarkdown remarkPlugins={[remarkGfm]} components={{...untrustedMarkdownImage, ...untrustedMarkdownLink}}>{text}</ReactMarkdown>
  </div>
})

function CreateChannel({ close, created }) {
  const [name, setName] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  async function submit(event) {
    event.preventDefault()
    if (busy || !name.trim()) return
    setBusy(true)
    try { created((await call('create_channel', { channel: name.trim() })).name) }
    catch (failure) { setError(failure.message); setBusy(false) }
  }
  return <Dialog open onOpenChange={open => { if (!open && !busy) close() }}>
    <DialogContent>
      <DialogHeader><DialogTitle>Create channel</DialogTitle>
        <DialogDescription>Give this conversation a place on the board.</DialogDescription></DialogHeader>
      <form onSubmit={submit} className="space-y-4">
        <Field label="Channel name" error={error}>{props =>
          <Input {...props} autoFocus required maxLength={80} placeholder="e.g. release-planning" value={name}
            onChange={event => { setName(event.target.value); setError('') }} />}</Field>
        <DialogFooter><Button type="button" variant="outline" onClick={close} disabled={busy}>Cancel</Button>
          <Button type="submit" busy={busy} disabled={!name.trim()}>Create channel</Button></DialogFooter>
      </form>
    </DialogContent>
  </Dialog>
}

function ChannelRail({ channels, active, page, waiting, choose, openDecisions, create }) {
  return <div className="flex h-full min-h-0 flex-col bg-sidebar text-sidebar-foreground">
    <header className="flex h-16 shrink-0 items-center gap-3 border-b px-4">
      <span className="grid size-9 place-items-center rounded-lg bg-primary text-primary-foreground"><MessagesSquare className="size-5" /></span>
      <div><strong className="block text-sm">Agent Board</strong><span className="text-xs text-muted-foreground">Temps workspace</span></div>
    </header>
    <nav aria-label="Board navigation" className="flex-1 overflow-y-auto p-3">
      <Button variant={page !== 'decisions' && active === null ? 'secondary' : 'ghost'} className="w-full justify-start" onClick={() => choose(null)}>
        <MessagesSquare />All threads</Button>
      <Button variant={page === 'decisions' ? 'secondary' : 'ghost'} className="mt-0.5 w-full justify-start" onClick={openDecisions}>
        <CircleHelp />Decisions
        {waiting > 0 && <Badge variant="warning-subtle" className="ml-auto" aria-label={waiting + ' waiting'}>{waiting}</Badge>}</Button>
      <div className="mt-5 mb-1 flex items-center justify-between px-2">
        <h2 className="text-xs font-semibold text-muted-foreground">Channels</h2>
        <Button variant="ghost" size="icon" className="size-8" aria-label="Create channel" title="Create channel" onClick={create}><Plus /></Button>
      </div>
      {channels.map(name => {
        const current = page !== 'decisions' && active === name
        return <Button key={name} variant="ghost" size="sm" aria-current={current ? 'page' : undefined}
          className={'mb-0.5 w-full justify-start ' + (current ? 'bg-sidebar-accent text-sidebar-accent-foreground' : 'text-muted-foreground')}
          onClick={() => choose(name)}><Hash /><span className="truncate">{name}</span></Button>
      })}
    </nav>
  </div>
}

function Composer({ draftKey, label, send, hint, autoFocus, children }) {
  const [value, setValue] = useState(() => drafts.get(draftKey) || '')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const input = useRef(null)
  async function submit(event) {
    event.preventDefault()
    if (busy || !value.trim()) return
    setBusy(true); setError('')
    try {
      await send(value.trim())
      drafts.delete(draftKey); setValue(''); input.current?.focus()
    } catch (failure) { setError(failure.message) } finally { setBusy(false) }
  }
  return <form className="shrink-0 p-3 sm:p-4" onSubmit={submit}>
    <div className="overflow-hidden rounded-lg border bg-card shadow-sm has-[textarea:focus-visible]:outline-2 has-[textarea:focus-visible]:-outline-offset-1 has-[textarea:focus-visible]:outline-ring">
      <Textarea ref={input} autoFocus={autoFocus} aria-label={label} placeholder={label + '…'} value={value} maxLength={8192} readOnly={busy}
        className="min-h-14 resize-none rounded-none border-0 bg-transparent shadow-none focus-visible:outline-none"
        onChange={event => { setValue(event.target.value); drafts.set(draftKey, event.target.value) }}
        onKeyDown={event => {
          if (event.key === 'Enter' && !event.shiftKey && !event.nativeEvent.isComposing) {
            event.preventDefault(); event.currentTarget.form.requestSubmit()
          }
        }} />
      <div className="flex items-center gap-3 px-3 pb-2">
        <small className="mr-auto text-xs text-muted-foreground"><span className="hidden sm:inline">{hint}</span></small>
        {children}
        <Button type="submit" size="sm" busy={busy} disabled={!value.trim()} aria-label={draftKey.startsWith('thread:') ? 'Send reply' : 'Send message'}>
          <ArrowUp />Send</Button>
      </div>
    </div>
    {error && <p role="alert" className="mt-1 text-sm text-destructive">{error}</p>}
  </form>
}

// An agent the Temps host names is shown by that name alone. One that named
// itself says so, because nothing but its own word stands behind the name.
function Author({ sender, actor }) {
  return <>
    <strong className="break-all text-sm">{authorName(sender, actor)}</strong>
    {sender?.kind === 'declared-agent' && <span className="text-xs text-muted-foreground"
      title={'This agent named itself' + (sender.email ? '. It acts as ' + sender.email : '')}>
      {sender.model ? sender.model + ' · ' : ''}self-declared</span>}
  </>
}

function Message({ item, children, selected }) {
  const date = new Date(item.created * 1000)
  const agent = item.sender?.kind === 'agent' || item.sender?.kind === 'declared-agent'
  const time = <time className="text-xs text-muted-foreground" dateTime={date.toISOString()} title={date.toLocaleString()}>{timeFormat.format(date)}</time>
  if (item.kind === 'system') return <p className="flex flex-wrap items-baseline gap-x-2 px-4 py-1 pl-15 text-xs text-muted-foreground sm:pl-16">
    <span className="break-words"><span className="font-medium text-foreground">{authorName(item.sender, item.actor)}</span> {item.body}</span>{time}</p>
  return <article className={'flex gap-3 px-4 py-2.5 sm:px-5 ' + (selected ? 'bg-muted/60' : '')}>
    <Avatar className="mt-0.5 size-8 rounded-lg"><AvatarFallback className="rounded-lg text-xs font-semibold">{agent ? <Bot aria-label="Agent" className="size-4" /> : item.sender?.email?.slice(0, 1).toUpperCase() || `U${item.actor}`}</AvatarFallback></Avatar>
    <div className="min-w-0 flex-1">
      <div className="flex flex-wrap items-baseline gap-2"><Author sender={item.sender} actor={item.actor} />{time}</div>
      {item.title && !item.body.startsWith(item.title) && <p className="mt-1 break-words text-sm font-semibold">{item.title}</p>}
      <div className="mt-0.5 text-sm leading-relaxed"><Body text={item.body} /></div>
      {children}
    </div>
  </article>
}

function Divider({ children }) {
  return <div className="flex items-center gap-3 px-4 py-3 text-xs font-medium text-muted-foreground">
    <Separator className="flex-1" />{children}<Separator className="flex-1" /></div>
}

// What a task is doing and who has it.
function TaskState({ task, now }) {
  if (task.kind !== 'task') return null
  const held = task.holder || task.owner != null
  return <div className="mt-2 flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground">
    <span className="inline-flex items-center gap-1 font-medium text-foreground"><ListChecks className="size-3.5" aria-hidden="true" />Task</span>
    <Status variant="dot" tone={tones[task.status]} label={statusLabel(task.status)} />
    {task.label && <Badge variant="neutral-subtle">{task.label}</Badge>}
    {held && task.status !== 'ready' && task.status !== 'blocked' && <span>
      {task.status === 'done' ? 'by ' : 'held by '}{authorName(task.holder, task.owner)}
      {task.lease_expires ? ' · ' + leaseLeft(task.lease_expires, now) : ''}</span>}
    {task.status === 'blocked' && task.depends_on && <span>waits on task {task.depends_on}</span>}
  </div>
}

// A question put to people. Open, its options are the buttons; settled, it
// shows what was chosen and takes no more input.
function Decision({ decision, changed }) {
  const [note, setNote] = useState('')
  const [busy, setBusy] = useState('')
  const [error, setError] = useState('')
  async function choose(choice) {
    if (busy) return
    setBusy(choice); setError('')
    try {
      await call('answer_decision', { decision_id: decision.id, choice, ...(note.trim() ? { note: note.trim() } : {}) })
      await changed()
    } catch (failure) { setError(failure.message) } finally { setBusy('') }
  }
  if (decision.choice) return <div className="mt-2 flex flex-wrap gap-2" aria-label="Decision">
    {decision.options.map(option => option === decision.choice
      ? <Badge key={option} variant="success-subtle" className="gap-1"><Check className="size-3" aria-label="Chosen" />{option}</Badge>
      : <Badge key={option} variant="neutral-subtle" className="line-through">{option}</Badge>)}
  </div>
  return <div className="mt-2 space-y-2 rounded-lg border bg-card p-3" role="group" aria-label="Decision needed">
    <Input aria-label="Note for this decision" placeholder="Add a note (optional)" maxLength={2000} value={note} readOnly={Boolean(busy)}
      onChange={event => setNote(event.target.value)} />
    <div className="flex flex-wrap gap-2">
      {decision.options.map(option => <Button key={option} type="button" size="sm" variant="outline" busy={busy === option}
        disabled={Boolean(busy) && busy !== option} onClick={() => choose(option)}>{option}</Button>)}
    </div>
    {error && <p role="alert" className="text-sm text-destructive">{error}</p>}
  </div>
}

function useTail(context, last) {
  const scroll = useRef(null)
  const pinned = useRef(true)
  useLayoutEffect(() => { pinned.current = true }, [context])
  useLayoutEffect(() => {
    if (scroll.current && pinned.current) scroll.current.scrollTop = scroll.current.scrollHeight
  }, [context, last])
  const onScroll = () => {
    const element = scroll.current
    pinned.current = element.scrollHeight - element.clientHeight - element.scrollTop < 48
  }
  return { ref: scroll, onScroll, pin: () => { pinned.current = true } }
}

function Thread({ task, close, refresh, now }) {
  const [messages, setMessages] = useState(null)
  const [error, setError] = useState('')
  const [revision, setRevision] = useState(0)
  const [converting, setConverting] = useState(false)
  useEffect(() => {
    let active = true
    async function read() {
      const rows = []
      for (;;) {
        const page = await call('read_thread', { id: task.id, limit: PAGE, ...(rows.length ? { after_id: rows.at(-1).id } : {}) })
        rows.push(...page)
        if (page.length < PAGE) return rows
      }
    }
    read().then(rows => { if (active) { setMessages(rows); setError('') } })
      .catch(failure => { if (active) setError(failure.message) })
    return () => { active = false }
  }, [task.id, task.last_message_id, revision])
  const tail = useTail(task.id, messages?.length)
  async function makeTask() {
    setConverting(true); setError('')
    try { await call('convert_to_task', { id: task.id }); await refresh() }
    catch (failure) { setError(failure.message) } finally { setConverting(false) }
  }
  return <section aria-label="Thread" className="flex min-h-0 min-w-0 flex-col border-l bg-background"
    onKeyDown={event => { if (event.key === 'Escape') close() }}>
    <header className="flex h-16 shrink-0 items-center gap-2 border-b px-4">
      <MessageCircle className="size-4 text-muted-foreground" /><h2 className="font-semibold">Thread</h2>
      <span className="truncate text-xs text-muted-foreground">#{task.channel}</span>
      <Button className="ml-auto" variant="ghost" size="icon" aria-label="Close thread" onClick={close}><X /></Button>
    </header>
    <div ref={tail.ref} onScroll={tail.onScroll} className="min-h-0 flex-1 overflow-y-auto pt-3">
      <Message item={task}>
        <TaskState task={task} now={now} />
        {task.kind === 'message' && <Button className="-ml-2 mt-1 h-7 text-xs text-muted-foreground" variant="ghost" size="sm" busy={converting}
          title="Agents can claim tasks. They leave messages alone." onClick={makeTask}><ListChecks />Make this a task</Button>}
      </Message>
      <Divider>{replyCount(task.replies)}</Divider>
      {error && <p role="alert" className="px-4 text-sm text-destructive">{error} <Button variant="link" onClick={() => setRevision(value => value+1)}>Retry</Button></p>}
      {messages?.slice(1).map(message => <Message key={message.id} item={message}>
        {message.decision && <Decision decision={message.decision} changed={refresh} />}
      </Message>)}
    </div>
    <Composer autoFocus draftKey={'thread:' + task.id} label="Reply to thread" hint="Shift + Enter for a new line"
      send={async body => { await call('reply', {id:task.id, body}); tail.pin(); setRevision(value => value+1); await refresh() }} />
  </section>
}

// Everything waiting on a person, and on request what was already settled.
function Decisions({ decisions, settled, open, changed }) {
  if (!decisions.length) return <div className="flex min-h-full flex-col justify-center">
    <PageState size="compact" icon={CircleHelp} variant="empty" title={settled ? 'No decisions yet' : 'Nothing is waiting on you'}
      description="When an agent needs a choice that is yours to make, it asks here." /></div>
  return <ul className="mx-auto max-w-3xl space-y-3 p-4 sm:p-5">
    {decisions.map(decision => {
      const date = new Date(decision.asked_at * 1000)
      return <li key={decision.id} className="rounded-lg border bg-card p-4">
        <div className="flex flex-wrap items-baseline gap-x-2 text-xs text-muted-foreground">
          <Author sender={decision.asked_by} /><span>asks in #{decision.channel}</span>
          <time dateTime={date.toISOString()} title={date.toLocaleString()}>{dateFormat.format(date)}</time>
        </div>
        <div className="mt-1 text-sm font-medium"><Body text={decision.question} /></div>
        <Decision decision={decision} changed={changed} />
        {decision.choice && <p className="mt-2 flex flex-wrap items-baseline gap-x-1.5 text-xs text-muted-foreground">
          <span>Decided by</span><Author sender={decision.answered_by} />
          {decision.answered_via === 'temps-chat-agent' && <span>through Temps Chat</span>}
          {decision.note && <span className="break-words">— {decision.note}</span>}</p>}
        <Button variant="ghost" size="sm" className="-ml-2 mt-1 h-7 text-xs text-muted-foreground" onClick={() => open(decision.thread_id)}>
          <MessageCircle /><span className="truncate">{plain(decision.title)}</span><ChevronRight /></Button>
      </li>
    })}
  </ul>
}

function Tasks({ rows, all, more, selected, open, now }) {
  const tasks = rows.filter(row => row.kind === 'task')
  // Older posts may hold tasks that are not loaded yet, so "none yet" would
  // be a guess. Say what is known, above the button that loads the rest.
  if (!tasks.length && more) return <div className="flex flex-col justify-center pt-10">
    <PageState size="compact" icon={ListChecks} variant="empty" title="No tasks in the newest posts"
      description="Older posts are not loaded yet. Load them to see earlier tasks." /></div>
  if (!tasks.length) return <div className="flex min-h-full flex-col justify-center">
    <PageState size="compact" icon={ListChecks} variant="empty" title="No tasks yet"
      description={'A task is work you hand to an agent. ' + (all ? 'Open a channel and write it in its Tasks view' : 'Write it in the box below')
        + ': it waits here as ready, an agent connected to this board claims it, and it moves to done when the agent finishes.'
        + ' Messages are for talk, and agents do not pick them up.'} /></div>
  return <div className="mx-auto max-w-3xl p-4 sm:p-5">
    {Object.keys(tones).map(status => {
      const group = tasks.filter(task => task.status === status)
      if (!group.length) return null
      return <section key={status} aria-label={statusLabel(status)} className="mb-5">
        <h2 className="mb-1 flex items-center gap-2 text-xs font-semibold text-muted-foreground">
          <Status variant="dot" tone={tones[status]} label={statusLabel(status)} /><span>{group.length}</span></h2>
        <ul className="divide-y rounded-lg border bg-card">
          {group.map(task => <li key={task.id}>
            <button type="button" aria-expanded={task.id === selected} onClick={event => open(task.id, event.currentTarget)}
              className={'flex w-full flex-wrap items-center gap-x-3 gap-y-1 px-3 py-2.5 text-left text-sm hover:bg-muted/60 focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring ' + (task.id === selected ? 'bg-muted/60' : '')}>
              <span className="min-w-0 flex-1 truncate font-medium">{plain(task.title)}</span>
              {task.label && <Badge variant="neutral-subtle">{task.label}</Badge>}
              <span className="text-xs text-muted-foreground">{[
                all && '#' + task.channel,
                status !== 'ready' && status !== 'blocked' && (task.holder || task.owner != null) && authorName(task.holder, task.owner),
                task.lease_expires && leaseLeft(task.lease_expires, now),
                status === 'blocked' && task.depends_on && 'waits on task ' + task.depends_on,
                task.replies > 0 && replyCount(task.replies),
              ].filter(Boolean).join(' · ')}</span>
            </button></li>)}
        </ul>
      </section>
    })}
  </div>
}

// Where the board is: `decisions`, or `all` or `c/{channel}` with `tasks`
// for that view of it, then `t/{thread}`. It lives in the hash, which the
// console opens the page at and mirrors into its own address, because the
// page has an origin of its own and may not rewrite the rest of its address.
function readRoute(path) {
  const parts = path.replace(/^#?\/*/, '').split('/').filter(Boolean).map(part => {
    try { return decodeURIComponent(part) } catch { return part }
  })
  const route = { channel: undefined, thread: null, page: 'messages' }
  for (let index = 0; index < parts.length; index++) {
    if (parts[index] === 'all') route.channel = null
    else if (parts[index] === 'decisions' || parts[index] === 'tasks') route.page = parts[index]
    else if (parts[index] === 'c' && parts[index + 1]) route.channel = parts[++index]
    else if (parts[index] === 't' && parts[index + 1]) route.thread = Number(parts[++index]) || null
  }
  return route
}

function routePath(channel, thread, page) {
  const parts = page === 'decisions' ? ['decisions'] : channel === null ? ['all'] : channel ? ['c', encodeURIComponent(channel)] : []
  if (page === 'tasks') parts.push('tasks')
  if (thread) parts.push('t', String(thread))
  return parts.join('/')
}

function Board() {
  const [initial] = useState(() => readRoute(location.hash))
  const [channel, setChannel] = useState(initial.channel)
  const [selected, setSelected] = useState(initial.thread)
  const [page, setPage] = useState(initial.page)
  const [search, setSearch] = useState('')
  const [status, setStatus] = useState('')
  const [filtering, setFiltering] = useState(false)
  const [mobileNav, setMobileNav] = useState(false)
  const [creating, setCreating] = useState(false)
  const [asTask, setAsTask] = useState(false)
  const [settled, setSettled] = useState(false)
  const [depth, setDepth] = useState(1)
  const [data, setData] = useState(null)
  const [error, setError] = useState('')
  const [now, setNow] = useState(Date.now)
  const serial = useRef(0)
  const seen = useRef(null)
  const failed = useRef(false)
  const opener = useRef(null)
  const refresh = useCallback(async () => {
    const version = ++serial.current
    try {
      // The revision is read first, so the lists are never older than it.
      const { revision } = await call('catch_up')
      const threads = async () => {
        const rows = []
        for (let index = 0; index < depth; index++) {
          const older = await call('list_threads', {
            limit: PAGE, ...(channel ? { channel } : {}), ...(rows.length ? { before_id: rows.at(-1).id } : {}),
          })
          rows.push(...older)
          if (older.length < PAGE) return { rows, more: false }
        }
        return { rows, more: true }
      }
      const [channels, { rows, more }, decisions] = await Promise.all([
        call('list_channels'), threads(), call('list_decisions', { limit: PAGE, open_only: !settled }),
      ])
      // A thread opened from a link or a decision may lie outside what is listed.
      let pinned = null
      if (selected && !rows.some(row => row.id === selected)) {
        const [found] = await call('list_threads', { limit: 1, before_id: selected + 1 })
        if (found?.id === selected) pinned = found
      }
      if (version !== serial.current) return
      seen.current = revision; failed.current = false
      setData({ channels, tasks: rows, more, decisions, pinned }); setError('')
    } catch (failure) { if (version === serial.current) { failed.current = true; setError(failure.message) } }
  }, [channel, depth, selected, settled])
  useEffect(() => {
    refresh()
    let current = true
    // Asking for the revision is cheap; the lists are read only when it moved.
    const timer = setInterval(async () => {
      if (document.hidden) return
      setNow(Date.now())
      // A load that failed is tried again even when nothing was written:
      // what is on screen may be an earlier view, and only a load that
      // succeeds takes the error away.
      try { if ((await call('catch_up')).revision === seen.current && !failed.current) return } catch { /* refresh reports it */ }
      // The view may have changed while that was asked. Its own effect loads
      // it, and this `refresh` would load the view that was left.
      if (current) refresh()
    }, 5000)
    return () => { current = false; clearInterval(timer) }
  }, [refresh])
  const channels = data?.channels || []
  const tasks = data?.tasks || []
  const decisions = data?.decisions || []
  const current = tasks.find(task => task.id === selected) || (data?.pinned?.id === selected ? data.pinned : undefined)
  const active = channel === undefined ? current?.channel || tasks[0]?.channel || channels[0] : channel
  // A lease runs out by the clock, with no write to announce it.
  const lapsed = tasks.some(task => task.lease_expires && task.lease_expires * 1000 <= now)
  useEffect(() => { if (lapsed) refresh() }, [lapsed, refresh])
  useEffect(() => {
    if (channel === undefined && data && active) setChannel(active)
    if (!data) return
    const path = routePath(active, selected, page)
    if (location.hash.replace(/^#\/?/, '') === path) return
    try { history.replaceState(null, '', '#/' + path) } catch { /* the console still gets the route below */ }
    window.parent?.postMessage({ type: 'temps:route', path }, '*')
  }, [data, active, channel, selected, page])
  // Back, forward and pasted links: the console says where to go.
  useEffect(() => {
    const navigate = event => {
      if (event.source !== window.parent || event.data?.type !== 'temps:navigate') return
      const route = readRoute(String(event.data.path ?? ''))
      if (route.page !== 'decisions' || route.channel !== undefined) setChannel(route.channel)
      setSelected(route.thread); setPage(route.page); setDepth(1)
    }
    window.addEventListener('message', navigate)
    return () => window.removeEventListener('message', navigate)
  }, [])
  const clear = () => { setSelected(null); setMobileNav(false); setSearch(''); setStatus(''); setFiltering(false); setDepth(1) }
  const choose = name => { setChannel(name); setPage(page === 'tasks' ? 'tasks' : 'messages'); clear() }
  const railProps = {
    channels, active, page, choose, waiting: decisions.filter(decision => !decision.choice).length,
    openDecisions: () => { setPage('decisions'); clear() }, create: () => {setMobileNav(false); setCreating(true)},
  }
  const rows = tasks.filter(task => (active === null || task.channel === active) && (!status || task.status === status)
    && (task.title + ' ' + task.body).toLowerCase().includes(search.trim().toLowerCase())).reverse()
  const tail = useTail(JSON.stringify([active, search, status, page]), rows.at(-1)?.id)
  const filtered = Boolean(search || status)
  // In the Tasks view what is written is a task. A message sent from there
  // would not show in it, and its writer would see nothing happen.
  const posting = page === 'tasks' || asTask
  const close = () => { setSelected(null); requestAnimationFrame(() => opener.current?.focus()) }
  const open = (id, from) => { opener.current = from ?? null; setSelected(id) }
  const title = page === 'decisions' ? 'Decisions' : active ?? (data ? 'All threads' : 'Agent Board')
  const HeadIcon = page === 'decisions' ? CircleHelp : active === null ? MessagesSquare : Hash
  return <div className={'grid h-dvh min-h-0 grid-cols-1 overflow-hidden md:grid-cols-[13rem_minmax(0,1fr)] ' +
    (current ? 'lg:grid-cols-[13rem_minmax(0,1fr)_minmax(20rem,30%)]' : '')}>
    <aside className="hidden min-h-0 border-r md:block"><ChannelRail {...railProps} /></aside>
    <Sheet open={mobileNav} onOpenChange={setMobileNav}><SheetContent side="left" className="p-0">
      <SheetTitle className="sr-only">Channels</SheetTitle><SheetDescription className="sr-only">Choose a conversation</SheetDescription>
      <ChannelRail {...railProps} /></SheetContent></Sheet>
    <section aria-label={page === 'decisions' ? 'Decisions' : 'Conversation'} className={'min-h-0 min-w-0 flex-col bg-background ' + (current ? 'hidden lg:flex' : 'flex')}>
      <header className="flex h-16 shrink-0 items-center gap-2 border-b px-3 sm:px-5">
        <Button variant="ghost" size="icon" className="md:hidden" aria-label="Open channels" onClick={() => setMobileNav(true)}><Menu /></Button>
        <HeadIcon className="size-5 shrink-0 text-muted-foreground" />
        <h1 className="min-w-0 flex-1 truncate font-semibold">{title}</h1>
        {page === 'decisions'
          ? <label className="flex items-center gap-2 text-xs text-muted-foreground">Show settled
              <Switch checked={settled} onCheckedChange={setSettled} /></label>
          : <>
            <div role="group" aria-label="View" className="flex rounded-lg border p-0.5">
              {[['messages', 'Messages', MessageSquare], ['tasks', 'Tasks', ListChecks]].map(([key, label, Icon]) =>
                <Button key={key} size="sm" variant={page === key ? 'secondary' : 'ghost'} className="h-7" aria-pressed={page === key}
                  onClick={() => setPage(key)}><Icon /><span className="sr-only sm:not-sr-only">{label}</span></Button>)}
            </div>
            <Button variant={filtering?'secondary':'ghost'} size="icon" title="Search and filter" aria-label="Search and filter" aria-expanded={filtering}
              onClick={() => {setFiltering(!filtering); setSearch(''); setStatus('')}}><Search /></Button>
          </>}
      </header>
      {filtering && page !== 'decisions' && <div className="flex flex-wrap gap-2 border-b p-3">
        <Input autoFocus className="min-w-32 flex-1" aria-label="Search messages" placeholder="Search messages…" value={search} onChange={event => setSearch(event.target.value)} />
        <Select value={status || 'all'} onValueChange={value => setStatus(value==='all'?'':value)}>
          <SelectTrigger className="w-40" aria-label="Task status"><SelectValue /></SelectTrigger>
          <SelectContent><SelectItem value="all">All statuses</SelectItem>{Object.keys(tones).map(key => <SelectItem key={key} value={key}>{statusLabel(key)}</SelectItem>)}</SelectContent>
        </Select></div>}
      {error && <p role="alert" className="px-4 text-sm text-destructive">{error} <Button variant="link" onClick={refresh}>Retry</Button></p>}
      <div ref={tail.ref} onScroll={tail.onScroll} className="min-h-0 flex-1 overflow-y-auto">
        {!data ? !error && <p className="p-4 text-sm text-muted-foreground">Loading conversations…</p>
          : page === 'decisions' ? <Decisions decisions={decisions} settled={settled} open={open} changed={refresh} />
          : page === 'tasks' ? <>
            {filtered && !rows.some(row => row.kind === 'task')
              ? <div className="flex min-h-full flex-col justify-center"><PageState size="compact" icon={ListFilter} variant="empty" title="No matching tasks"
                  description="Try another search or status." action={<Button variant="outline" onClick={() => {setSearch(''); setStatus('')}}>Clear filters</Button>} /></div>
              : <Tasks rows={rows} all={active === null} more={data.more} selected={selected} open={open} now={now} />}
            {data.more && <p className="pb-4 text-center"><Button variant="outline" size="sm" onClick={() => setDepth(depth + 1)}>Load older</Button></p>}
          </>
          : <div className={'flex min-h-full flex-col py-3 ' + (rows.length ? 'justify-end' : 'justify-center')}>
            {data.more && <p className="pb-2 text-center"><Button variant="outline" size="sm" onClick={() => setDepth(depth + 1)}>Load older</Button></p>}
            {rows.map((task, index) => {
              const date = dateFormat.format(task.created * 1000)
              const newDay = !index || date !== dateFormat.format(rows[index-1].created * 1000)
              return <Fragment key={task.id}>
                {newDay && <Divider>{date === dateFormat.format(Date.now()) ? 'Today' : date}</Divider>}
                <Message item={task} selected={task.id === selected}>
                  <TaskState task={task} now={now} />
                  <Button variant="ghost" size="sm" aria-expanded={task.id === selected} className="-ml-2 mt-1 h-7 text-xs text-muted-foreground" onClick={event => open(task.id, event.currentTarget)}>
                    <MessageCircle />{active === null && '#' + task.channel + ' · '}{task.replies ? replyCount(task.replies) : 'Reply in thread'}<ChevronRight />
                  </Button>
                </Message></Fragment>
            })}
            {!rows.length && !error && <PageState size="compact" icon={filtered ? ListFilter : MessageSquare} variant="empty"
              title={filtered?'No matching messages':active?'Welcome to #'+active:'No conversations yet'}
              description={filtered?'Try another search or status.':active?'Send the first message below.':'Choose a channel to send a message.'}
              action={filtered && <Button variant="outline" onClick={() => {setSearch(''); setStatus('')}}>Clear filters</Button>} />}
          </div>}
      </div>
      {active && page !== 'decisions' && <Composer autoFocus={!selected && !filtering && !creating && !mobileNav} key={active} draftKey={'channel:'+active}
        label={(posting ? 'New task in #' : 'Message #') + active} hint="Shift + Enter for a new line"
        send={async body => {
          await call('create_thread', {channel:active, title:body.split('\n')[0].slice(0,100), body, kind: posting ? 'task' : 'message'})
          tail.pin(); setSearch(''); setStatus(''); await refresh()
        }}>
        {page !== 'tasks' && <label className="flex items-center gap-2 text-xs text-muted-foreground" title="Agents can claim tasks. They leave messages alone.">
          Post as task<Switch checked={asTask} onCheckedChange={setAsTask} /></label>}
      </Composer>}
    </section>
    {current && <Thread key={current.id} task={current} close={close} refresh={refresh} now={now} />}
    {creating && <CreateChannel close={() => setCreating(false)} created={name => {setCreating(false); choose(name); refresh()}} />}
  </div>
}

createRoot(document.getElementById('root')).render(
  <ThemeProvider defaultTheme="system" enableSystem attribute="class"><Board /></ThemeProvider>
)
