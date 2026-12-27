import { useState } from 'react'
import { useQuery, useMutation, useQueryClient } from '@tanstack/react-query'
import { useTranslation } from 'react-i18next'
import { ArrowRight } from 'lucide-react'
import { api } from '@/api/credentials'
import { useModels } from '@/hooks/use-credentials'
import { useCodexAccountModels, useCodexEnabled } from '@/hooks/use-codex'
import { toast } from '@/lib/toast'
import { Card } from './ui/card'
import { Button } from './ui/button'
import { Input } from './ui/input'
import { Select } from './ui/select'

type Rule = { source: string; target: string; enabled: boolean }
const key = ['model-mappings']
const url = '/model-mappings'

export function ModelMappingsPage() {
  const { t } = useTranslation()
  const client = useQueryClient()
  const { data: rules, isError, refetch } = useQuery({
    queryKey: key,
    queryFn: async () => (await api.get<Rule[]>(url)).data,
    refetchOnWindowFocus: false,
  })
  const [editing, setEditing] = useState<Rule>()
  const kiro = useModels()
  const config = useCodexEnabled()
  const codex = useCodexAccountModels(config.data?.enabled === true)
  const ids = new Set([...(kiro.data?.data ?? []), ...(codex.data?.data ?? [])].map(m => m.id))
  const save = useMutation({
    mutationFn: (next: Rule[]) => api.put(url, { previous: rules, rules: next }),
    onSuccess: (_, next) => {
      client.setQueryData(key, next)
      setEditing(undefined)
    },
    onError: (error: { response?: { status?: number } }) => {
      const conflict = error.response?.status === 409
      toast.error(t(conflict ? 'mappings.conflict' : 'mappings.failed'))
      if (conflict) { setEditing(undefined); void refetch() }
    },
  })
  if (isError) return <Button onClick={() => refetch()}>{t('mappings.retry')}</Button>
  if (!rules) return <div role="status">…</div>

  return <section className="space-y-5">
    <div>
      <h2 className="text-xl font-semibold">{t('mappings.title')}</h2>
      <p className="mt-1 text-sm text-muted-foreground">{t('mappings.hint')}</p>
    </div>
    <Card className="p-5">
      <form key={editing?.source} onSubmit={event => {
        event.preventDefault()
        const form = new FormData(event.currentTarget)
        const source = String(form.get('source')).trim()
        const target = String(form.get('target')).trim()
        if (!source || !target || source === target || rules.some(r => r.source === source && r.source !== editing?.source)) {
          toast.error(t('mappings.invalid'))
          return
        }
        const rule = { source, target, enabled: editing?.enabled ?? true }
        const node = event.currentTarget
        save.mutate(editing ? rules.map(r => r.source === editing.source ? rule : r) : [...rules, rule],
          { onSuccess: () => node.reset() })
      }}>
        <fieldset disabled={save.isPending} className="flex flex-wrap items-end gap-3">
          <label className="min-w-48 flex-1 space-y-2 text-sm font-medium">
            <span>{t('mappings.source')}</span>
            <Select required name="source" defaultValue={editing?.source ?? ''}>
              <option value="" disabled>{t('mappings.chooseSource')}</option>
              {editing && !ids.has(editing.source) && <option value={editing.source}>{editing.source}</option>}
              {[...ids].map(id => <option key={id} value={id}>{id}</option>)}
            </Select>
          </label>
          <label className="min-w-48 flex-1 space-y-2 text-sm font-medium">
            <span>{t('mappings.target')}</span>
            <Input required name="target" defaultValue={editing?.target} list="target-models" />
          </label>
          <datalist id="target-models">{[...ids].map(id => <option key={id} value={id} />)}</datalist>
          <Button type="submit">{t(editing ? 'mappings.save' : 'mappings.add')}</Button>
          {editing && <Button type="button" variant="outline" onClick={() => setEditing(undefined)}>{t('mappings.cancel')}</Button>}
        </fieldset>
      </form>
    </Card>
    <Card className="divide-y">
      {!rules.length && <p className="p-8 text-center text-sm text-muted-foreground">{t('mappings.empty')}</p>}
      {rules.map(rule => <div key={rule.source} className="flex flex-wrap items-center gap-4 p-4 text-sm">
        <div className="flex min-w-0 flex-1 basis-80 items-center gap-3 break-all font-mono">
          <span>{rule.source}</span><ArrowRight size={16} className="shrink-0 text-muted-foreground" /><span>{rule.target}</span>
        </div>
        <fieldset disabled={save.isPending || !!editing} className="flex items-center gap-2">
          <label className="flex items-center gap-2">
            <input type="checkbox" checked={rule.enabled} onChange={() => save.mutate(rules.map(r => r === rule ? { ...r, enabled: !r.enabled } : r))} />
            {t('mappings.enabled')}
          </label>
          <Button size="sm" variant="outline" onClick={() => setEditing(rule)}>{t('mappings.edit')}</Button>
          <Button size="sm" variant="ghost" className="text-destructive" onClick={() => {
            if (window.confirm(t('mappings.confirm', rule))) save.mutate(rules.filter(r => r !== rule))
          }}>{t('mappings.delete')}</Button>
        </fieldset>
      </div>)}
    </Card>
  </section>
}
