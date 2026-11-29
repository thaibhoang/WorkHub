import { useQuery } from '@tanstack/react-query'
import { Link } from 'react-router'
import { PageHeader } from '@/components/PageHeader'
import { ProposalsTable } from '@/components/proposals'
import { Skeleton } from '@/components/ui/skeleton'
import { api, fmtAgo, type InboxQuestion } from '@/lib/api'
import { ApiDown, RunsTable } from './Runs'

/** Everything waiting on a human: agent questions, gate reviews, improvement proposals, then blocked tasks. */
export default function Inbox() {
  const { data, isLoading, error } = useQuery({ queryKey: ['tasks'], queryFn: () => api.tasks() })
  const inbox = useQuery({ queryKey: ['inbox'], queryFn: api.inbox })
  const proposals = useQuery({ queryKey: ['proposals', 'inbox'], queryFn: () => api.proposals('inbox') })
  const failed = error ?? inbox.error
  if (failed) return <ApiDown error={failed} />
  const questions = inbox.data?.questions ?? []
  const gates = data?.filter((t) => t.status === 'awaiting_gate') ?? []
  const blocked = data?.filter((t) => t.status === 'blocked') ?? []
  const props = proposals.data ?? []
  return (
    <>
      <PageHeader title="Inbox" description="Tasks and factory changes waiting for a human decision." />
      {isLoading || inbox.isLoading || proposals.isLoading ? (
        <Skeleton className="h-40" />
      ) : questions.length + gates.length + blocked.length + props.length === 0 ? (
        <p className="rounded-lg border border-dashed p-10 text-center text-sm text-muted-foreground">
          Nothing needs you right now.
        </p>
      ) : (
        <div className="grid gap-8">
          {questions.length ? (
            <section>
              <h2 className="mb-2 text-sm font-medium">Needs input ({questions.length})</h2>
              <QuestionList rows={questions} />
            </section>
          ) : null}
          {gates.length ? (
            <section>
              <h2 className="mb-2 text-sm font-medium">Review gates ({gates.length})</h2>
              <RunsTable rows={gates} />
            </section>
          ) : null}
          {props.length ? (
            <section>
              <h2 className="mb-2 text-sm font-medium">Improvement proposals ({props.length})</h2>
              <ProposalsTable rows={props} />
            </section>
          ) : null}
          {blocked.length ? (
            <section>
              <h2 className="mb-2 text-sm font-medium">Blocked ({blocked.length})</h2>
              <RunsTable rows={blocked} />
            </section>
          ) : null}
        </div>
      )}
    </>
  )
}

function QuestionList({ rows }: { rows: InboxQuestion[] }) {
  return (
    <ul className="divide-y rounded-lg border">
      {rows.map(({ task, pending }) => (
        <li key={task.task_id} className="grid gap-1 p-3 text-sm">
          <div className="flex flex-wrap items-baseline gap-x-3">
            <Link to={`/runs/${task.task_id}`} className="font-medium hover:underline">
              {task.title}
            </Link>
            <span className="font-mono text-xs text-muted-foreground">{pending.stage}</span>
            {task.waiting_since ? (
              <span className="ml-auto text-xs text-muted-foreground">asked {fmtAgo(task.waiting_since)}</span>
            ) : null}
          </div>
          <p className="truncate text-muted-foreground">
            {pending.questions[0]?.text}
            {pending.questions.length > 1 ? ` (+${pending.questions.length - 1} more)` : ''}
          </p>
        </li>
      ))}
    </ul>
  )
}
