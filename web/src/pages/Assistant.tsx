import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Archive, Bot, Check, ChevronRight, Loader2, Plus, Send, ShieldAlert, Square, X } from 'lucide-react'
import { useEffect, useRef, useState, type ComponentProps, type KeyboardEvent } from 'react'
import Markdown, { type Components } from 'react-markdown'
import { Link, useNavigate, useParams } from 'react-router'
import remarkGfm from 'remark-gfm'
import { toast } from 'sonner'
import { Button } from '@/components/ui/button'
import { Skeleton } from '@/components/ui/skeleton'
import { Textarea } from '@/components/ui/textarea'
import { api, assistantApi, fmtAgo, fmtMs, fmtUsd, type ThreadDetail, type WhEvent } from '@/lib/api'
import { cn } from '@/lib/utils'
import { ApiDown } from './Runs'

/** Sent by the buttons on a confirmation card. */
const CONFIRM_TEXT = 'Confirmed, go ahead.'
const DECLINE_TEXT = 'No, cancel that.'

const SUGGESTIONS = [
  'What needs my attention right now?',
  "Summarize today's runs and what they cost.",
  'Which improvement proposals are open?',
  'Show me the blocked tasks and why they are blocked.',
]

/** The chat assistant: threads on the left, the open conversation on the right. */
export default function Assistant() {
  const { id } = useParams()
  return (
    <div className="flex h-[calc(100svh-7rem)] gap-4 md:h-[calc(100svh-3rem)]">
      <ThreadList active={id} className={cn(id && 'hidden md:flex')} />
      <div className={cn('min-w-0 flex-1 flex-col', id ? 'flex' : 'hidden md:flex')}>
        {id ? <Conversation key={id} id={id} /> : <NewThread />}
      </div>
    </div>
  )
}

function ThreadList({ active, className }: { active?: string; className?: string }) {
  const { data, isLoading, error } = useQuery({ queryKey: ['threads'], queryFn: () => assistantApi.threads() })
  return (
    <aside className={cn('flex w-full shrink-0 flex-col gap-2 md:w-60', className)}>
      <div className="flex items-center justify-between">
        <h1 className="text-xl font-semibold tracking-tight">Assistant</h1>
        <Button asChild size="sm" variant="outline">
          <Link to="/assistant">
            <Plus /> New chat
          </Link>
        </Button>
      </div>
      <div className="-mx-1 flex-1 overflow-y-auto px-1">
        {error ? (
          <ApiDown error={error} />
        ) : isLoading ? (
          <Skeleton className="h-24" />
        ) : !data?.length ? (
          <p className="px-1 py-4 text-sm text-muted-foreground">No conversations yet.</p>
        ) : (
          <ul className="grid grid-cols-1 gap-0.5">
            {data.map((t) => (
              <li key={t.thread_id}>
                <Link
                  to={'/assistant/' + t.thread_id}
                  className={cn(
                    'block min-w-0 rounded-md px-2 py-1.5 text-sm hover:bg-muted',
                    active === t.thread_id && 'bg-muted font-medium',
                  )}
                >
                  <span className="flex items-center gap-1.5">
                    {t.status === 'running' ? <Loader2 className="size-3 shrink-0 animate-spin text-muted-foreground" /> : null}
                    <span className="truncate">{t.title || 'Untitled'}</span>
                  </span>
                  <span className="mt-0.5 flex justify-between gap-2 text-xs font-normal text-muted-foreground">
                    <span className="truncate">{t.last_message ?? ' '}</span>
                    <span className="shrink-0">{fmtAgo(t.updated_at)}</span>
                  </span>
                </Link>
              </li>
            ))}
          </ul>
        )}
      </div>
    </aside>
  )
}

function useAssistantOn() {
  const { data } = useQuery({ queryKey: ['system'], queryFn: api.system, staleTime: 60_000 })
  return data?.assistant
}

function NewThread() {
  const navigate = useNavigate()
  const qc = useQueryClient()
  const on = useAssistantOn()
  const create = useMutation({
    mutationFn: (text: string) => assistantApi.create(text),
    onSuccess: ({ thread_id }) => {
      qc.invalidateQueries({ queryKey: ['threads'] })
      navigate('/assistant/' + thread_id)
    },
    onError: (e) => toast.error(e.message),
  })
  return (
    <div className="flex flex-1 flex-col items-center justify-center gap-6 px-2">
      <div className="text-center">
        <Bot className="mx-auto size-8 text-muted-foreground" />
        <h2 className="mt-2 text-lg font-medium">What should I do?</h2>
        <p className="mt-1 max-w-md text-sm text-muted-foreground">
          I act on WorkHub as you: create and start tasks, approve gates, answer agents, summarize runs, manage proposals and
          benchmarks. I ask before anything hard to undo.
        </p>
      </div>
      {on === false ? <Offline /> : null}
      <div className="grid w-full max-w-2xl gap-2 sm:grid-cols-2">
        {SUGGESTIONS.map((s) => (
          <button
            key={s}
            disabled={!on || create.isPending}
            onClick={() => create.mutate(s)}
            className="rounded-lg border p-3 text-left text-sm text-muted-foreground hover:bg-muted hover:text-foreground disabled:opacity-50"
          >
            {s}
          </button>
        ))}
      </div>
      <Composer className="w-full max-w-2xl" disabled={!on} busy={create.isPending} onSend={(t) => create.mutate(t)} autoFocus />
    </div>
  )
}

function Offline() {
  return (
    <p className="rounded-md border border-warn/40 bg-warn/10 px-3 py-2 text-sm">
      The assistant is not running on this server (started with <code className="font-mono">--no-assistant</code>?).
      Old conversations can still be read.
    </p>
  )
}

function Conversation({ id }: { id: string }) {
  const qc = useQueryClient()
  const navigate = useNavigate()
  const { data, isLoading, error } = useQuery({
    queryKey: ['thread', id],
    queryFn: () => assistantApi.thread(id),
    // The live stream refreshes it; polling only covers a dropped connection mid-turn.
    refetchInterval: (q) => (q.state.data?.state.running ? 4000 : false),
  })
  const refresh = () => {
    qc.invalidateQueries({ queryKey: ['thread', id] })
    qc.invalidateQueries({ queryKey: ['threads'] })
  }
  const send = useMutation({
    mutationFn: (text: string) => assistantApi.send(id, text),
    onSuccess: refresh,
    onError: (e) => toast.error(e.message),
  })
  const stop = useMutation({ mutationFn: () => assistantApi.stop(id), onSuccess: refresh, onError: (e) => toast.error(e.message) })
  const archive = useMutation({
    mutationFn: () => assistantApi.archive(id),
    onSuccess: () => {
      qc.invalidateQueries({ queryKey: ['threads'] })
      navigate('/assistant')
    },
    onError: (e) => toast.error(e.message),
  })

  const bottom = useRef<HTMLDivElement>(null)
  const count = data?.events.length ?? 0
  // A block body: an effect must return nothing or a cleanup function, and newer
  // Chrome returns a Promise from scrollIntoView, which React would call on unmount.
  useEffect(() => {
    bottom.current?.scrollIntoView({ block: 'end' })
  }, [count])

  if (error) return <ApiDown error={error} />
  if (isLoading || !data) return <Skeleton className="h-64" />
  const { state } = data
  const items = conversation(data)
  const canSend = data.assistant && !state.running && !state.archived && !send.isPending

  return (
    <>
      <div className="flex items-center gap-2 border-b pb-3">
        <Button asChild size="icon-sm" variant="ghost" className="md:hidden">
          <Link to="/assistant" aria-label="Back">
            <ChevronRight className="rotate-180" />
          </Link>
        </Button>
        <div className="min-w-0 flex-1">
          <h2 className="truncate font-medium">{state.title || 'Untitled'}</h2>
          <p className="text-xs text-muted-foreground">
            {state.turns} {state.turns === 1 ? 'answer' : 'answers'} · {fmtUsd(state.cost_usd, 3)}
            {state.archived ? ' · archived' : ''}
          </p>
        </div>
        {!state.archived ? (
          <Button size="sm" variant="ghost" disabled={state.running || archive.isPending} onClick={() => archive.mutate()}>
            <Archive /> Archive
          </Button>
        ) : null}
      </div>

      <div className="flex-1 overflow-y-auto py-4">
        <div className="mx-auto grid max-w-3xl gap-3 px-1">
          {items.map((it, i) => (
            <ItemView
              key={i}
              item={it}
              running={state.running}
              // A confirmation is open until the user says something after it.
              pending={!state.running && !state.archived && i > items.findLastIndex((x) => x.kind === 'user')}
              onAnswer={canSend ? (t) => send.mutate(t) : undefined}
            />
          ))}
          {state.running ? (
            <div className="flex items-center gap-2 text-sm text-muted-foreground">
              <Loader2 className="size-4 animate-spin" />
              {state.stop_requested ? 'Stopping…' : 'Working…'}
              {!state.stop_requested ? (
                <Button size="xs" variant="outline" onClick={() => stop.mutate()} disabled={stop.isPending}>
                  <Square /> Stop
                </Button>
              ) : null}
            </div>
          ) : null}
          <div ref={bottom} />
        </div>
      </div>

      {!data.assistant ? <Offline /> : null}
      {!state.archived ? (
        <Composer
          className="mx-auto w-full max-w-3xl"
          disabled={!data.assistant || state.running}
          busy={send.isPending}
          onSend={(t) => send.mutate(t)}
          placeholder={state.running ? 'Wait for the answer, or stop it…' : 'Reply…'}
          autoFocus
          canSend={canSend}
        />
      ) : null}
    </>
  )
}

// ---------- the conversation, from the thread's events ----------

type ToolResult = { output: string; is_error: boolean; confirm: { action: string } | null }
type Item =
  | { kind: 'user'; text: string; at: string }
  | { kind: 'reply'; text: string }
  | { kind: 'tool'; tool: string; input: unknown; result?: ToolResult }
  | { kind: 'confirm'; action: string }
  | { kind: 'completed'; cost_usd: number; duration_ms: number }
  | { kind: 'failed'; class: string; message: string }
  | { kind: 'stopped' }

function conversation(d: ThreadDetail): Item[] {
  const items: Item[] = []
  const calls = new Map<string, Extract<Item, { kind: 'tool' }>>()
  // Confirmation requests go after the agent's own words, at the end of the turn.
  let confirms: Item[] = []
  const endTurn = () => {
    items.push(...confirms)
    confirms = []
  }
  for (const e of d.events as WhEvent[]) {
    const p = e.payload
    switch (e.type) {
      case 'UserMessaged':
        items.push({ kind: 'user', text: p.text, at: e.meta.occurred_at })
        break
      case 'AssistantReplied':
        items.push({ kind: 'reply', text: p.text })
        break
      case 'ToolCalled': {
        const it = { kind: 'tool' as const, tool: p.tool, input: p.input }
        calls.set(p.tool_use_id, it)
        items.push(it)
        break
      }
      case 'ToolReturned': {
        const it = calls.get(p.tool_use_id)
        if (it) it.result = { output: p.output, is_error: p.is_error, confirm: p.confirm ?? null }
        if (p.confirm) confirms.push({ kind: 'confirm', action: p.confirm.action })
        break
      }
      case 'TurnCompleted':
        endTurn()
        items.push({ kind: 'completed', cost_usd: p.cost_usd, duration_ms: p.duration_ms })
        break
      case 'TurnFailed':
        endTurn()
        items.push({ kind: 'failed', class: p.class, message: p.message })
        break
      case 'TurnStopped':
        endTurn()
        items.push({ kind: 'stopped' })
        break
    }
  }
  endTurn()
  return items
}

function ItemView({
  item,
  running,
  pending,
  onAnswer,
}: {
  item: Item
  running: boolean
  pending: boolean
  onAnswer?: (text: string) => void
}) {
  switch (item.kind) {
    case 'user':
      return (
        <div className="ml-auto max-w-[85%] rounded-2xl rounded-br-sm bg-primary px-3.5 py-2 text-sm whitespace-pre-wrap text-primary-foreground">
          {item.text}
        </div>
      )
    case 'reply':
      return <Md text={item.text} />
    case 'tool':
      return <ToolCard item={item} running={running} />
    case 'confirm':
      return <ConfirmCard action={item.action} open={pending} onAnswer={onAnswer} />
    case 'completed':
      return (
        <p className="text-xs text-muted-foreground">
          {fmtUsd(item.cost_usd, 3)} · {fmtMs(item.duration_ms)}
        </p>
      )
    case 'failed':
      return (
        <p className="rounded-md border border-fail/40 bg-fail/5 px-3 py-2 text-sm">
          <span className="font-medium text-fail">The answer failed ({item.class}).</span>{' '}
          <span className="text-muted-foreground">{item.message}</span>
        </p>
      )
    case 'stopped':
      return <p className="text-xs text-muted-foreground">Stopped.</p>
  }
}

function ToolCard({ item, running }: { item: Extract<Item, { kind: 'tool' }>; running: boolean }) {
  const r = item.result
  const icon = !r ? (
    running ? <Loader2 className="size-3.5 animate-spin" /> : <X className="size-3.5 text-muted-foreground" />
  ) : r.confirm ? (
    <ShieldAlert className="size-3.5 text-warn" />
  ) : r.is_error ? (
    <X className="size-3.5 text-fail" />
  ) : (
    <Check className="size-3.5 text-ok" />
  )
  const input = item.input && typeof item.input === 'object' && Object.keys(item.input).length ? item.input : null
  return (
    <details className="group rounded-md border bg-muted/30 text-xs">
      <summary className="flex cursor-pointer list-none items-center gap-1.5 px-2.5 py-1.5 text-muted-foreground select-none">
        <ChevronRight className="size-3.5 transition-transform group-open:rotate-90" />
        {icon}
        <span className="font-mono text-foreground">{item.tool}</span>
        {input ? <span className="truncate font-mono">{brief(input)}</span> : null}
      </summary>
      <div className="grid gap-2 border-t px-2.5 py-2">
        {input ? <Pre label="input" text={JSON.stringify(input, null, 2)} /> : null}
        {r ? <Pre label={r.is_error ? 'error' : 'output'} text={pretty(r.output)} /> : null}
      </div>
    </details>
  )
}

function ConfirmCard({ action, open, onAnswer }: { action: string; open: boolean; onAnswer?: (text: string) => void }) {
  return (
    <div className="rounded-lg border border-warn/50 bg-warn/10 p-3 text-sm">
      <p className="flex items-center gap-1.5 font-medium">
        <ShieldAlert className="size-4 text-warn" /> Needs your confirmation
      </p>
      <p className="mt-1">{action}</p>
      {open ? (
        <div className="mt-2 flex gap-2">
          <Button size="sm" disabled={!onAnswer} onClick={() => onAnswer?.(CONFIRM_TEXT)}>
            <Check /> Confirm
          </Button>
          <Button size="sm" variant="outline" disabled={!onAnswer} onClick={() => onAnswer?.(DECLINE_TEXT)}>
            <X /> Cancel
          </Button>
        </div>
      ) : null}
    </div>
  )
}

function Pre({ label, text }: { label: string; text: string }) {
  return (
    <div>
      <p className="mb-0.5 text-[10px] tracking-wide text-muted-foreground uppercase">{label}</p>
      <pre className="max-h-72 overflow-auto rounded bg-background p-2 font-mono text-[11px] whitespace-pre-wrap break-all">{text}</pre>
    </div>
  )
}

/** One line of a tool's arguments, for the collapsed card. */
function brief(input: object): string {
  return Object.entries(input)
    .map(([k, v]) => k + '=' + (typeof v === 'string' ? v : JSON.stringify(v)))
    .join(' ')
}

function pretty(s: string): string {
  try {
    return JSON.stringify(JSON.parse(s), null, 2)
  } catch {
    return s
  }
}

function Composer({
  onSend,
  disabled,
  busy,
  canSend = true,
  placeholder = 'Ask or tell the assistant…',
  autoFocus,
  className,
}: {
  onSend: (text: string) => void
  disabled?: boolean
  busy?: boolean
  canSend?: boolean
  placeholder?: string
  autoFocus?: boolean
  className?: string
}) {
  const [text, setText] = useState('')
  const submit = () => {
    const t = text.trim()
    if (!t || disabled || busy || !canSend) return
    onSend(t)
    setText('')
  }
  const onKey = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.key === 'Enter' && !e.shiftKey && !e.nativeEvent.isComposing) {
      e.preventDefault()
      submit()
    }
  }
  return (
    <div className={cn('relative', className)}>
      <Textarea
        value={text}
        onChange={(e) => setText(e.target.value)}
        onKeyDown={onKey}
        placeholder={placeholder}
        disabled={disabled}
        autoFocus={autoFocus}
        rows={2}
        className="max-h-48 resize-none pr-12"
      />
      <Button
        size="icon-sm"
        className="absolute right-2 bottom-2"
        onClick={submit}
        disabled={disabled || busy || !canSend || !text.trim()}
        aria-label="Send"
      >
        {busy ? <Loader2 className="animate-spin" /> : <Send />}
      </Button>
    </div>
  )
}

// ---------- markdown ----------

function MdLink({ href, children, ...rest }: ComponentProps<'a'>) {
  const cls = 'font-medium text-primary underline underline-offset-2'
  if (href?.startsWith('/'))
    return (
      <Link to={href} className={cls}>
        {children}
      </Link>
    )
  return (
    <a {...rest} href={href} className={cls} target="_blank" rel="noreferrer">
      {children}
    </a>
  )
}

/** A markdown element with our classes (react-markdown also passes its AST `node`, which must not reach the DOM). */
function styled<T extends 'p' | 'ul' | 'ol' | 'li' | 'h3' | 'h4' | 'blockquote' | 'pre' | 'th' | 'td' | 'code'>(Tag: T, cls: string) {
  return function El({ node, className, ...p }: ComponentProps<T> & { node?: unknown }) {
    void node
    const Comp = Tag as 'div'
    return <Comp className={cn(cls, className)} {...(p as ComponentProps<'div'>)} />
  }
}

const MD: Components = {
  a: ({ node, ...p }) => {
    void node
    return <MdLink {...p} />
  },
  p: styled('p', 'my-2 first:mt-0 last:mb-0'),
  ul: styled('ul', 'my-2 list-disc pl-5'),
  ol: styled('ol', 'my-2 list-decimal pl-5'),
  li: styled('li', 'my-0.5'),
  h1: styled('h3', 'mt-3 mb-1 font-semibold'),
  h2: styled('h3', 'mt-3 mb-1 font-semibold'),
  h3: styled('h4', 'mt-3 mb-1 font-medium'),
  blockquote: styled('blockquote', 'my-2 border-l-2 pl-3 text-muted-foreground'),
  code: styled('code', 'rounded bg-muted px-1 py-0.5 font-mono text-[0.85em]'),
  pre: styled('pre', 'my-2 overflow-x-auto rounded-md bg-muted p-3 text-xs [&_code]:bg-transparent [&_code]:p-0'),
  table: ({ node, ...p }) => {
    void node
    return (
      <div className="my-2 overflow-x-auto">
        <table className="w-full border-collapse text-xs" {...p} />
      </div>
    )
  },
  th: styled('th', 'border-b px-2 py-1 text-left font-medium'),
  td: styled('td', 'border-b px-2 py-1 align-top'),
}

function Md({ text }: { text: string }) {
  return (
    <div className="text-sm leading-relaxed break-words">
      <Markdown remarkPlugins={[remarkGfm]} components={MD}>
        {text}
      </Markdown>
    </div>
  )
}
