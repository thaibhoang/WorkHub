import { Send } from 'lucide-react'
import { useState } from 'react'
import { Button } from '@/components/ui/button'
import { Textarea } from '@/components/ui/textarea'
import { fmtTime, type Answer, type Question, type StageConversation, type Turn } from '@/lib/api'

/**
 * One draft per question; "Send answers" submits them all. Same rules as
 * `wh_core::check_answers`: every question answered; with several questions an
 * option or text (not both), with one question both are allowed.
 */
export function AnswerForm({
  questions,
  disabled,
  onSubmit,
}: {
  questions: Question[]
  disabled: boolean
  onSubmit: (answers: Answer[]) => void
}) {
  const [drafts, setDrafts] = useState(() => questions.map(() => ({ option: null as string | null, text: '' })))
  const single = questions.length === 1
  const set = (i: number, patch: Partial<(typeof drafts)[number]>) =>
    setDrafts((all) => all.map((d, j) => (j === i ? { ...d, ...patch } : d)))
  const complete = drafts.every((d) => d.option !== null || d.text.trim())

  return (
    <form
      className="grid gap-4"
      onSubmit={(e) => {
        e.preventDefault()
        onSubmit(drafts.map((d) => ({ option: d.option, text: d.text.trim() ? d.text : null })))
      }}
    >
      {questions.map((q, i) => (
        <fieldset key={i} className="grid gap-2">
          <legend className="mb-2 text-sm font-medium whitespace-pre-wrap">{q.text}</legend>
          {q.options.length ? (
            <div className="flex flex-wrap gap-2">
              {q.options.map((o, j) => {
                const selected = drafts[i].option === o
                return (
                  <Button
                    key={j}
                    type="button"
                    size="sm"
                    variant={selected ? 'default' : 'outline'}
                    className="h-auto min-h-8 py-1 text-left whitespace-normal"
                    aria-pressed={selected}
                    onClick={() => set(i, selected ? { option: null } : { option: o, ...(single ? {} : { text: '' }) })}
                  >
                    {o}
                  </Button>
                )
              })}
            </div>
          ) : null}
          <Textarea
            rows={2}
            aria-label={`Answer to: ${q.text}`}
            placeholder={q.options.length ? (single ? 'Add a note or write your own answer' : 'Or write your own answer') : 'Your answer'}
            value={drafts[i].text}
            onChange={(e) =>
              set(i, { text: e.target.value, ...(!single && e.target.value.trim() ? { option: null } : {}) })
            }
          />
        </fieldset>
      ))}
      <div>
        <Button type="submit" disabled={disabled || !complete}>
          <Send /> Send answers
        </Button>
      </div>
    </form>
  )
}

/** Questions and answers of each stage, like a chat. */
export function Conversation({ stages }: { stages: StageConversation[] }) {
  return (
    <>
      {stages.map((s) => (
        <section key={s.stage}>
          <h3 className="mb-2 text-sm font-medium">
            Questions from <span className="font-mono">{s.stage}</span>
          </h3>
          <ol className="grid gap-3">
            {s.turns.map((t, i) => (
              <ConversationTurn key={i} turn={t} />
            ))}
          </ol>
        </section>
      ))}
    </>
  )
}

function ConversationTurn({ turn }: { turn: Turn }) {
  return (
    <li className="grid gap-2 text-sm">
      <div className="mr-8 grid gap-1 justify-self-start rounded-lg bg-muted/60 p-3">
        <span className="text-xs text-muted-foreground">Agent · {fmtTime(turn.asked_at)}</span>
        {turn.questions.map((q, i) => (
          <div key={i}>
            <p className="whitespace-pre-wrap">{q.text}</p>
            {q.options.length ? <p className="text-xs text-muted-foreground">Options: {q.options.join(' · ')}</p> : null}
          </div>
        ))}
      </div>
      {turn.answers ? (
        <div className="ml-8 grid gap-1 justify-self-end rounded-lg border p-3">
          <span className="text-xs text-muted-foreground">
            {turn.auto ? 'answered automatically' : turn.answered_by}
            {turn.answered_at ? ` · ${fmtTime(turn.answered_at)}` : ''}
          </span>
          {turn.answers.map((a, i) => (
            <p key={i} className="whitespace-pre-wrap">
              {[a.option, a.text].filter(Boolean).join(' — ')}
            </p>
          ))}
        </div>
      ) : (
        <p className="ml-8 justify-self-end text-xs text-muted-foreground">Not answered.</p>
      )}
    </li>
  )
}
