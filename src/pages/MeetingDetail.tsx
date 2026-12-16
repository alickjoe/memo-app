import { useState, useEffect, useRef } from 'react'
import { useParams, useNavigate } from 'react-router-dom'
import { useTranslation } from 'react-i18next'
import MinutesPanel from '../components/MinutesPanel'
import TranscriptStream from '../components/TranscriptStream'
import TaskStatusBar from '../components/TaskStatusBar'
import { useSettingsStore } from '../stores/settings'
import type { Minutes, MinutesDetailLevel, MeetingTask } from '../types/minutes'

interface Meeting {
  id: string
  title: string
  audio_path: string
  duration_seconds: number
  created_at: string
  status: string
  error_message?: string | null
}

interface TranscriptSegment {
  speaker: string
  text: string
  start_time: number
  end_time: number
  version?: number
}

export default function MeetingDetail() {
  const { id } = useParams<{ id: string }>()
  const navigate = useNavigate()
  const { t } = useTranslation()
  const uiLanguage = useSettingsStore((s) => s.settings.ui_language) || 'en'
  const [meeting, setMeeting] = useState<Meeting | null>(null)
  const [minutes, setMinutes] = useState<Minutes | null>(null)
  const [transcripts, setTranscripts] = useState<TranscriptSegment[]>([])
  const [transcriptVersions, setTranscriptVersions] = useState<number[]>([])
  const [activeVersion, setActiveVersion] = useState<number>(0)
  const [editingTitle, setEditingTitle] = useState(false)
  const [title, setTitle] = useState('')
  const [activeTab, setActiveTab] = useState<'summary' | 'transcript'>('summary')
  const [isRetranscribing, setIsRetranscribing] = useState(false)
  const [pendingRetranscribeVersion, setPendingRetranscribeVersion] = useState<number | null>(null)
  const [retranscribeError, setRetranscribeError] = useState(false)
  const [retranscribeErrorMessage, setRetranscribeErrorMessage] = useState('')
  const [isRegenerating, setIsRegenerating] = useState(false)
  const [regenerateDone, setRegenerateDone] = useState(false)
  const [taskError, setTaskError] = useState<{ kind: 'regenerate' | 'retranscribe'; message: string } | null>(null)
  const [retranscribeStage, setRetranscribeStage] = useState<string | null>(null)
  const [task, setTask] = useState<MeetingTask | null>(null)
  const [showRegenerateDialog, setShowRegenerateDialog] = useState(false)
  const defaultDetailLevel = (useSettingsStore((s) => s.settings.llm_minutes_detail) || 'detailed') as MinutesDetailLevel
  const [regenerateLevel, setRegenerateLevel] = useState<MinutesDetailLevel>(defaultDetailLevel)
  const wsRef = useRef<WebSocket | null>(null)
  const pollRef = useRef<NodeJS.Timeout | null>(null)
  const retranscribePollRef = useRef<NodeJS.Timeout | null>(null)
  const manualVersionRef = useRef(false)
  // 重新生成终态判定守卫：点击瞬间 meeting.status 还是旧终态（done/error），
  // 乐观置 processing 发生在 POST 返回后；未观察到进行中状态前禁止终态判定
  const regenPendingSeenRef = useRef(false)

  useEffect(() => {
    loadMeeting()
    return () => {
      wsRef.current?.close()
      if (pollRef.current) clearInterval(pollRef.current)
      if (retranscribePollRef.current) clearInterval(retranscribePollRef.current)
    }
  }, [id])

  // 监听 meeting 状态变化，建立 WebSocket / 轮询
  useEffect(() => {
    if (!meeting || !id) return
    if (meeting.status !== 'recording' && meeting.status !== 'processing') return

    // 清理之前的连接
    wsRef.current?.close()
    if (pollRef.current) clearInterval(pollRef.current)

    // WebSocket 监听 minutes_ready
    let ws: WebSocket | null = null
    let cancelled = false
    const connectWs = async () => {
      const backendUrl = await window.electronAPI?.getBackendUrl()
      if (cancelled || !backendUrl) return
      const wsUrl = backendUrl.replace('http', 'ws') + `/ws/transcript/${id}`
      ws = new WebSocket(wsUrl)
      ws.onmessage = (event) => {
        const data = JSON.parse(event.data)
        if (data.type === 'retranscribe_done') {
          setPendingRetranscribeVersion(null)
          setIsRetranscribing(false)
          setRetranscribeError(false)
          setRetranscribeStage(null)
          setActiveVersion(data.version)
          manualVersionRef.current = false
          loadMeeting()
          ws?.close()
          if (pollRef.current) clearInterval(pollRef.current)
          if (retranscribePollRef.current) { clearInterval(retranscribePollRef.current); retranscribePollRef.current = null }
        } else if (data.type === 'minutes_ready') {
          setRetranscribeStage(null)
          loadMeeting()
          ws?.close()
          if (pollRef.current) clearInterval(pollRef.current)
        } else if (data.type === 'speakers_updated') {
          // 会后重聚类完成：说话人标签已重写，重新拉取
          loadMeeting()
        } else if (data.type === 'diarization_degraded') {
          console.warn('[Memo] 声纹识别引擎不可用:', data.error)
        } else if (data.type === 'retranscribe_stage') {
          setRetranscribeStage(data.stage)
        } else if (data.type === 'minutes_error') {
          setRetranscribeStage(null)
          // 生成纪要失败（regenerate / retranscribe 共用终态事件）
          if (isRegenerating) {
            setIsRegenerating(false)
            setTaskError({ kind: 'regenerate', message: localizeTaskError(data.message) || t('meeting.regenerateFailed') })
          } else if (isRetranscribing) {
            setIsRetranscribing(false)
            setPendingRetranscribeVersion(null)
            setRetranscribeError(true)
            setRetranscribeErrorMessage(localizeTaskError(data.message) || t('meeting.retranscribeFailed'))
            if (retranscribePollRef.current) { clearInterval(retranscribePollRef.current); retranscribePollRef.current = null }
          }
        }
      }
      wsRef.current = ws
    }
    connectWs()

    // 兜底轮询：每 3 秒刷新
    pollRef.current = setInterval(async () => {
      try {
        const backendUrl = await window.electronAPI?.getBackendUrl()
        const res = await fetch(`${backendUrl}/api/meetings/${id}`)
        if (res.ok) {
          const data = await res.json()
          if (data.meeting.status === 'done' || data.meeting.status === 'error') {
            loadMeeting()
            if (pollRef.current) clearInterval(pollRef.current)
            ws?.close()
          }
        }
      } catch { /* ignore */ }
    }, 3000)

    return () => {
      cancelled = true
      ws?.close()
      if (pollRef.current) clearInterval(pollRef.current)
    }
  }, [meeting?.status, id])

  const loadMeeting = async () => {
    try {
      const backendUrl = await window.electronAPI?.getBackendUrl()
      const res = await fetch(`${backendUrl}/api/meetings/${id}`)
      if (res.ok) {
        const data = await res.json()
        setMeeting(data.meeting)
        setMinutes(data.minutes)
        setTranscripts(data.transcripts || [])
        setTranscriptVersions(data.transcript_versions || [])
        // 自动选择最新版本（除非用户手动切换过）
        const versions: number[] = data.transcript_versions || []
        if (versions.length > 0 && !manualVersionRef.current) {
          setActiveVersion(Math.max(...versions))
        }
        setTitle(data.meeting.title)
        // 后台任务状态由后端保存：离开页面再回来时据此恢复横幅与阶段
        const current: MeetingTask | null = data.task ?? null
        setTask(current)
        if (current?.stage) setRetranscribeStage(current.stage)
        if (current?.kind === 'retranscribe' && current.version !== null) {
          setIsRetranscribing(true)
          setPendingRetranscribeVersion(current.version)
          if (!retranscribePollRef.current) startRetranscribePoll(current.version)
        } else if (current?.kind === 'regenerate') {
          regenPendingSeenRef.current = true
          setIsRegenerating(true)
        }
        // 重转写完成检测：目标版本号已出现且后台任务结束
        if (pendingRetranscribeVersion !== null && versions.includes(pendingRetranscribeVersion) && !current) {
          setIsRetranscribing(false)
          setPendingRetranscribeVersion(null)
          setRetranscribeError(false)
          setActiveVersion(pendingRetranscribeVersion)
          manualVersionRef.current = false
        }
        // 重转写失败检测
        if (pendingRetranscribeVersion !== null && data.meeting.status === 'error') {
          setIsRetranscribing(false)
          setPendingRetranscribeVersion(null)
          setRetranscribeError(true)
        }
      }
    } catch (err) {
      console.error('Failed to load meeting:', err)
    }
  }

  // error_message 里的特殊标记 → 本地化文案；其余原样展示（后端写入的异常摘要）
  const localizeTaskError = (raw?: string | null): string => {
    if (!raw) return ''
    if (raw === 'INTERRUPTED_BY_RESTART') return t('meeting.taskInterrupted')
    return raw.length > 300 ? `${raw.slice(0, 300)}...` : raw
  }

  // 重转写阶段 → 横幅后缀（转写中 / 修正说话人标签 / 生成纪要中）
  const stageSuffix = (): string => {
    if (!retranscribeStage) return ''
    const key = retranscribeStage === 'transcribing' ? 'meeting.stageTranscribing'
      : retranscribeStage === 'reclustering' ? 'meeting.stageReclustering'
        : 'meeting.stageMinutes'
    return ` — ${t(key)}`
  }

  const openRegenerateDialog = () => {
    if (isRegenerating || isRetranscribing) return
    setRegenerateLevel(defaultDetailLevel)
    setShowRegenerateDialog(true)
  }

  const handleRegenerate = async (level: MinutesDetailLevel) => {
    setShowRegenerateDialog(false)
    if (isRegenerating || isRetranscribing) return
    regenPendingSeenRef.current = false
    setIsRegenerating(true)
    setRegenerateDone(false)
    setTaskError(null)
    try {
      const backendUrl = await window.electronAPI?.getBackendUrl()
      const res = await fetch(`${backendUrl}/api/meetings/${id}/regenerate`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ detail_level: level }),
      })
      if (!res.ok) {
        const errData = await res.json().catch(() => ({ error: '' }))
        const msg: string = errData.error || ''
        setTaskError({
          kind: 'regenerate',
          message: msg.includes('No transcript') ? t('meeting.regenerateNoTranscript') : (msg || t('meeting.regenerateFailed')),
        })
        setIsRegenerating(false)
        return
      }
      // 乐观置 processing：详情页 WS 效应会立刻连接（收 minutes_ready/minutes_error），
      // 既有 3 秒状态轮询作为 WS 失效时的兜底
      setMeeting((prev) => (prev ? { ...prev, status: 'processing', error_message: null } : prev))
      setTimeout(() => loadMeeting(), 200)
    } catch (err) {
      console.error('Failed to regenerate:', err)
      setTaskError({ kind: 'regenerate', message: String(err) })
      setIsRegenerating(false)
    }
  }

  // 重新生成终态：跟随 meeting.status（WS minutes_ready / 轮询 / minutes_error 都汇聚到这里）
  useEffect(() => {
    if (!isRegenerating) return
    if (meeting?.status === 'processing' || meeting?.status === 'recording') {
      // 观察到进行中状态后，后续的 done/error 才是本次重新生成的真实终态
      regenPendingSeenRef.current = true
      return
    }
    // 点击瞬间 status 仍是旧终态（done/error），未见到 processing 前不触发终态，
    // 避免点击瞬间把旧终态误判为本次结果（瞬间闪 done/旧错误横幅）
    if (!regenPendingSeenRef.current) return
    if (meeting?.status === 'done') {
      setIsRegenerating(false)
      setRegenerateDone(true)
      setTaskError(null)
      const timer = setTimeout(() => setRegenerateDone(false), 3000)
      return () => clearTimeout(timer)
    }
    if (meeting?.status === 'error') {
      setIsRegenerating(false)
      setTaskError({
        kind: 'regenerate',
        message: localizeTaskError(meeting?.error_message) || t('meeting.regenerateFailed'),
      })
    }
    // 重新生成终态：跟随 meeting.status（WS minutes_ready / 轮询 / minutes_error 都汇聚到这里）
    // meeting/error_message 通过闭包读取；deps 只保留状态触发源
  }, [isRegenerating, meeting?.status])

  // 专用轮询：等待重转写目标版本出现或失败，兜底 WebSocket（点击按钮与回到页面恢复共用）
  const startRetranscribePoll = (version: number) => {
    if (retranscribePollRef.current) clearInterval(retranscribePollRef.current)
    retranscribePollRef.current = setInterval(async () => {
      try {
        const pollUrl = await window.electronAPI?.getBackendUrl()
        const pollRes = await fetch(`${pollUrl}/api/meetings/${id}`)
        if (pollRes.ok) {
          const pollData = await pollRes.json()
          const versions: number[] = pollData.transcript_versions || []
          // 成功：目标版本号出现且后台任务已结束
          if (versions.includes(version) && !pollData.task) {
            setIsRetranscribing(false)
            setPendingRetranscribeVersion(null)
            setRetranscribeError(false)
            setActiveVersion(version)
            manualVersionRef.current = false
            loadMeeting()
            if (retranscribePollRef.current) { clearInterval(retranscribePollRef.current); retranscribePollRef.current = null }
            return
          }
          // 失败：状态变为 error（展示后端落库的具体原因）
          if (pollData.meeting.status === 'error') {
            setIsRetranscribing(false)
            setPendingRetranscribeVersion(null)
            setRetranscribeError(true)
            const raw: string | null = pollData.meeting.error_message || null
            setRetranscribeErrorMessage(localizeTaskError(raw) || t('meeting.retranscribeFailed'))
            if (retranscribePollRef.current) { clearInterval(retranscribePollRef.current); retranscribePollRef.current = null }
            return
          }
        }
      } catch { /* ignore */ }
    }, 2000)
  }

  const handleRetranscribe = async () => {
    if (!id || !window.confirm(t('meeting.confirmRetranscribe'))) return
    setIsRetranscribing(true)
    setRetranscribeError(false)
    setRetranscribeErrorMessage('')
    manualVersionRef.current = false
    try {
      const backendUrl = await window.electronAPI?.getBackendUrl()
      const res = await fetch(`${backendUrl}/api/meetings/${id}/retranscribe`, { method: 'POST' })
      if (res.ok) {
        const data = await res.json()
        setPendingRetranscribeVersion(data.version)
        setTimeout(() => loadMeeting(), 100)
        startRetranscribePoll(data.version)
      } else {
        const errData = await res.json().catch(() => ({ error: '' }))
        const msg = errData.error || ''
        setIsRetranscribing(false)
        setRetranscribeError(true)
        setRetranscribeErrorMessage(
          msg.includes('No audio') ? t('meeting.retranscribeNoAudio')
          : msg.includes('not found') ? t('meeting.retranscribeNoAudio')
          : t('meeting.retranscribeFailed')
        )
      }
    } catch (err) {
      console.error('Failed to retranscribe:', err)
      setIsRetranscribing(false)
      setRetranscribeError(true)
      setRetranscribeErrorMessage(t('meeting.retranscribeFailed'))
    }
  }

  const handleExport = (type: 'markdown' | 'txt') => {
    if (!minutes) return
    let content = ''

    const transcriptText = filteredTranscripts
      .map((seg) => `[${seg.speaker}] ${seg.text}`)
      .join('\n')

    const topics = minutes.topics ?? []
    const list = (items: string[] | undefined, bullet: string) => (items ?? []).map((x) => `${bullet}${x}`).join('\n')
    const topicLines = (headingPrefix: string) => topics
      .map((tp) => [
        `${headingPrefix}${tp.title}`,
        tp.background && `${t('minutes.topicBackground')}: ${tp.background}`,
        tp.discussion && `${t('minutes.topicDiscussion')}: ${tp.discussion}`,
        tp.conclusion && `${t('minutes.topicConclusion')}: ${tp.conclusion}`,
      ].filter(Boolean).join('\n'))
      .join('\n\n')
    // 与 MinutesPanel 相同顺序；详细档新增板块为空时省略
    const sections = (markdown: boolean): [string, string, boolean][] => [
      [t('export.summary'), minutes.summary, true],
      [t('export.keyPoints'), list(minutes.key_points, '- '), true],
      [t('minutes.topics'), topicLines(markdown ? '### ' : '* '), false],
      [t('minutes.decisions'), list(minutes.decisions, '- '), false],
      [t('minutes.keyFigures'), list(minutes.key_figures, '- '), false],
      [t('export.actionItems'), list(minutes.action_items, markdown ? '- [ ] ' : '[ ] '), true],
      [t('minutes.openQuestions'), list(minutes.open_questions, '- '), false],
      [t('export.nextSteps'), minutes.next_steps, true],
    ]

    if (type === 'markdown') {
      content = `# ${meeting?.title || t('export.title')}\n\n`
      content += `**${t('meeting.date')}**: ${meeting?.created_at}\n`
      content += `**${t('meeting.duration')}**: ${Math.floor((meeting?.duration_seconds || 0) / 60)} ${uiLanguage === 'zh' ? '分钟' : 'min'}\n\n`
      for (const [title, body, always] of sections(true)) {
        if (body || always) content += `## ${title}\n${body}\n\n`
      }
      if (transcriptText) {
        content += `## ${t('export.transcript')}\n${transcriptText}\n`
      }
    } else {
      content = `${meeting?.title || t('export.title')}\n`
      content += `${t('meeting.date')}: ${meeting?.created_at}\n`
      content += `${t('meeting.duration')}: ${Math.floor((meeting?.duration_seconds || 0) / 60)} ${uiLanguage === 'zh' ? '分钟' : 'min'}\n\n`
      for (const [title, body, always] of sections(false)) {
        if (body || always) content += `${title}:\n${body}\n\n`
      }
      if (transcriptText) {
        content += `${t('export.transcript')}:\n${transcriptText}\n`
      }
    }

    const blob = new Blob([content], { type: 'text/plain' })
    const url = URL.createObjectURL(blob)
    const a = document.createElement('a')
    a.href = url
    a.download = `${meeting?.title || 'meeting'}.${type === 'markdown' ? 'md' : 'txt'}`
    a.click()
    URL.revokeObjectURL(url)
  }

  const handleSaveTitle = async () => {
    if (!id) return
    const trimmedTitle = title.trim() || t('meeting.untitled')
    setTitle(trimmedTitle)
    setEditingTitle(false)
    try {
      const backendUrl = await window.electronAPI?.getBackendUrl()
      const res = await fetch(`${backendUrl}/api/meetings/${id}`, {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ title: trimmedTitle }),
      })
      if (res.ok) {
        setMeeting((prev) => prev ? { ...prev, title: trimmedTitle } : prev)
      } else {
        // 保存失败，恢复原标题
        setTitle(meeting?.title || t('meeting.untitled'))
      }
    } catch {
      setTitle(meeting?.title || t('meeting.untitled'))
    }
  }

  const handleDelete = async () => {
    if (!id || !window.confirm(t('meeting.confirmDelete'))) return
    try {
      const backendUrl = await window.electronAPI?.getBackendUrl()
      await fetch(`${backendUrl}/api/meetings/${id}`, { method: 'DELETE' })
      navigate('/')
    } catch (err) {
      console.error('Failed to delete meeting:', err)
    }
  }

  const formatDateTime = (dateStr: string): string => {
    const d = new Date(dateStr)
    const locale = uiLanguage === 'zh' ? 'zh-CN' : 'en-US'
    const datePart = d.toLocaleDateString(locale, { month: 'short', day: 'numeric' })
    const timePart = d.toLocaleTimeString(locale, { hour: '2-digit', minute: '2-digit', second: '2-digit', hour12: false })
    return `${datePart} ${timePart}`
  }

  const formatDuration = (seconds: number): string => {
    const m = Math.floor(seconds / 60)
    const s = seconds % 60
    return `${m}${t('meeting.durationMin')}${s}${t('meeting.durationSec')}`
  }

  // 根据 activeVersion 过滤转写记录
  const filteredTranscripts = activeVersion > 0
    ? transcripts.filter((seg) => (seg.version || 1) === activeVersion)
    : transcripts

  if (!meeting) {
    return (
      <div className="flex items-center justify-center h-screen text-gray-400">
        {t('meeting.loading')}
      </div>
    )
  }

  return (
    <div className="flex flex-col h-screen bg-gray-50">
      {/* 顶部栏 */}
      <div className="bg-white border-b border-gray-200 px-6 py-3 flex items-center gap-4">
        <button
          onClick={() => navigate('/')}
          className="text-gray-400 hover:text-gray-600"
        >
          &larr;
        </button>
        {editingTitle ? (
          <input
            type="text"
            value={title}
            onChange={(e) => setTitle(e.target.value)}
            onBlur={handleSaveTitle}
            onKeyDown={(e) => e.key === 'Enter' && handleSaveTitle()}
            className="text-lg font-semibold bg-transparent border-b border-primary-400 outline-none"
            autoFocus
          />
        ) : (
          <h1
            className="text-lg font-semibold text-gray-900 cursor-pointer hover:text-primary-600"
            onClick={() => setEditingTitle(true)}
          >
            {title || t('meeting.untitled')}
          </h1>
        )}
        <span className="text-sm text-gray-400">
          {formatDateTime(meeting.created_at)} &middot; {formatDuration(meeting.duration_seconds)}
        </span>
        <div className="flex-1" />
        {meeting.status === 'done' && transcriptVersions.length > 1 && (
          <select
            value={activeVersion}
            onChange={(e) => {
              setActiveVersion(Number(e.target.value))
              manualVersionRef.current = true
            }}
            className="px-2 py-1.5 text-sm border border-gray-200 rounded-md bg-white"
          >
            {transcriptVersions.map((v) => (
              <option key={v} value={v}>
                {v === 1 ? `${t('meeting.version')} ${v} (${t('meeting.versionOriginal')})` : `${t('meeting.version')} ${v}`}
              </option>
            ))}
          </select>
        )}
        <button
          onClick={openRegenerateDialog}
          disabled={isRegenerating || isRetranscribing || meeting.status === 'processing' || meeting.status === 'recording'}
          className="px-3 py-1.5 text-sm border border-gray-200 rounded-md hover:bg-gray-50 disabled:opacity-50 disabled:cursor-not-allowed"
        >
          {isRegenerating ? t('meeting.regenerating') : t('meeting.regenerate')}
        </button>
        <button
          onClick={handleRetranscribe}
          disabled={isRetranscribing || isRegenerating || meeting.status === 'processing' || meeting.status === 'recording'}
          className="px-3 py-1.5 text-sm border border-primary-200 text-primary-600 rounded-md hover:bg-primary-50 disabled:opacity-50 disabled:cursor-not-allowed"
        >
          {isRetranscribing ? t('meeting.retranscribing') : t('meeting.retranscribe')}
        </button>
        <button
          onClick={() => handleExport('markdown')}
          className="px-3 py-1.5 text-sm border border-gray-200 rounded-md hover:bg-gray-50"
        >
          {t('meeting.exportMd')}
        </button>
        <button
          onClick={() => handleExport('txt')}
          className="px-3 py-1.5 text-sm border border-gray-200 rounded-md hover:bg-gray-50"
        >
          {t('meeting.exportTxt')}
        </button>
        <button
          onClick={handleDelete}
          className="px-3 py-1.5 text-sm border border-red-200 text-red-600 rounded-md hover:bg-red-50"
        >
          {t('meeting.delete')}
        </button>
      </div>

      {/* 重新生成纪要：本次使用的详细程度（不修改全局设置） */}
      {showRegenerateDialog && (
        <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/30" role="dialog">
          <div className="bg-white rounded-lg shadow-lg p-5 w-80 space-y-4">
            <h2 className="text-sm font-semibold text-gray-800">{t('meeting.regenerateDialogTitle')}</h2>
            <div>
              <label htmlFor="regenerate-level" className="block text-sm text-gray-500 mb-1">
                {t('settings.minutesDetail')}
              </label>
              <select
                id="regenerate-level"
                value={regenerateLevel}
                onChange={(e) => setRegenerateLevel(e.target.value as MinutesDetailLevel)}
                className="w-full px-3 py-2 border border-gray-200 rounded-md text-sm"
              >
                <option value="concise">{t('settings.minutesDetailConcise')}</option>
                <option value="standard">{t('settings.minutesDetailStandard')}</option>
                <option value="detailed">{t('settings.minutesDetailDetailed')}</option>
              </select>
              <p className="text-xs text-gray-400 mt-1">{t('meeting.regenerateDialogHint')}</p>
            </div>
            <div className="flex justify-end gap-2">
              <button
                onClick={() => setShowRegenerateDialog(false)}
                className="px-3 py-1.5 text-sm border border-gray-200 rounded-md hover:bg-gray-50"
              >
                {t('common.cancel')}
              </button>
              <button
                onClick={() => handleRegenerate(regenerateLevel)}
                className="px-3 py-1.5 text-sm bg-primary-500 text-white rounded-md hover:bg-primary-600"
              >
                {t('meeting.regenerateConfirm')}
              </button>
            </div>
          </div>
        </div>
      )}

      {/* 任务进行中 / 结果反馈横幅 */}
      {isRegenerating && (
        <TaskStatusBar
          text={t('meeting.regenerating')}
          hint={t('meeting.retranscribeHint')}
          startedAt={task?.kind === 'regenerate' ? task.started_at : null}
        />
      )}
      {regenerateDone && (
        <div className="bg-green-50 border-b border-green-200 px-6 py-2.5">
          <span className="text-sm text-green-700 font-medium">{t('meeting.regenerateDone')}</span>
        </div>
      )}
      {taskError?.kind === 'regenerate' && (
        <div className="bg-red-50 border-b border-red-200 px-6 py-2.5 flex items-center gap-3">
          <span className="text-sm text-red-700">
            {t('meeting.regenerateFailed')}{taskError.message ? `: ${taskError.message}` : ''}
          </span>
          <button
            onClick={() => setTaskError(null)}
            className="ml-auto text-xs text-red-500 hover:text-red-700 underline"
          >
            {t('meeting.dismissError')}
          </button>
        </div>
      )}
      {isRetranscribing && pendingRetranscribeVersion !== null && (
        <TaskStatusBar
          text={`${t('meeting.retranscribingStatus')} (v${pendingRetranscribeVersion})${stageSuffix()}`}
          hint={t('meeting.retranscribeHint')}
          startedAt={task?.kind === 'retranscribe' ? task.started_at : null}
        />
      )}
      {/* 录音结束后后端自动精转（非手动触发）：由后端 task 或 retranscribe_stage 事件驱动 */}
      {!isRetranscribing && !isRegenerating && meeting.status === 'processing'
        && (task?.kind === 'live_refine' || (!task && retranscribeStage)) && (
        <TaskStatusBar
          text={`${t('meeting.autoRetranscribing')}${stageSuffix()}`}
          hint={t('meeting.autoRetranscribeHint')}
          startedAt={task?.started_at}
        />
      )}
      {!isRetranscribing && !isRegenerating && meeting.status === 'processing'
        && (task?.kind === 'import' || task?.kind === 'minutes') && (
        <TaskStatusBar text={t('meeting.generating')} startedAt={task.started_at} />
      )}
      {retranscribeError && (
        <div className="bg-red-50 border-b border-red-200 px-6 py-2.5 flex items-center gap-3">
          <span className="text-sm text-red-700">{retranscribeErrorMessage || t('meeting.retranscribeFailed')}</span>
          <button
            onClick={() => { setRetranscribeError(false); setRetranscribeErrorMessage('') }}
            className="ml-auto text-xs text-red-500 hover:text-red-700 underline"
          >
            {t('meeting.dismissError')}
          </button>
        </div>
      )}

      {/* 内容区 */}
      <div className="flex-1 flex flex-col overflow-hidden">
        {/* Tab 栏 */}
        <div className="bg-white border-b border-gray-200 px-6 flex gap-0">
          <button
            onClick={() => setActiveTab('summary')}
            className={`px-4 py-2.5 text-sm font-medium border-b-2 transition-colors ${
              activeTab === 'summary'
                ? 'border-primary-500 text-primary-600'
                : 'border-transparent text-gray-500 hover:text-gray-700'
            }`}
          >
            {t('meeting.summary')}
          </button>
          <button
            onClick={() => setActiveTab('transcript')}
            className={`px-4 py-2.5 text-sm font-medium border-b-2 transition-colors ${
              activeTab === 'transcript'
                ? 'border-primary-500 text-primary-600'
                : 'border-transparent text-gray-500 hover:text-gray-700'
            }`}
          >
            {t('meeting.transcript')}
            {filteredTranscripts.length > 0 && (
              <span className="ml-1.5 px-1.5 py-0.5 text-xs bg-gray-100 rounded-full">
                {filteredTranscripts.length}
              </span>
            )}
          </button>
        </div>

        {/* Tab 内容 */}
        <div className="flex-1 overflow-y-auto px-6 py-4">
          {activeTab === 'summary' ? (
            meeting.status === 'processing' || meeting.status === 'recording' ? (
              <div className="flex flex-col items-center justify-center h-full gap-3 text-gray-400 text-sm">
                <div className="w-6 h-6 border-2 border-primary-400 border-t-transparent rounded-full animate-spin" />
                {t('meeting.generating')}
              </div>
            ) : minutes ? (
              <div className="max-w-3xl mx-auto">
                <MinutesPanel minutes={minutes} />
              </div>
            ) : (
              <div className="flex items-center justify-center h-full text-gray-400 text-sm">
                {t('meeting.noMinutes')}
              </div>
            )
          ) : transcripts.length > 0 ? (
            <div className="max-w-3xl mx-auto">
              <TranscriptStream segments={filteredTranscripts} />
            </div>
          ) : meeting.status === 'recording' ? (
            <div className="flex items-center justify-center h-full text-gray-400 text-sm">
              {t('meeting.waitingTranscript')}
            </div>
          ) : (
            <div className="flex items-center justify-center h-full text-gray-400 text-sm">
              {t('meeting.noTranscript')}
            </div>
          )}
        </div>
      </div>
    </div>
  )
}
