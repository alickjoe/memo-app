/** One topic of detailed minutes. */
export interface MinutesTopic {
  title: string
  background: string
  discussion: string
  conclusion: string
}

export type MinutesDetailLevel = 'concise' | 'standard' | 'detailed'

/** Minutes as returned by `GET /api/meetings/{id}`; the detailed sections are `[]` for other levels / older minutes. */
export interface Minutes {
  summary: string
  key_points: string[]
  action_items: string[]
  next_steps: string
  language?: string | null
  topics?: MinutesTopic[]
  decisions?: string[]
  key_figures?: string[]
  open_questions?: string[]
  detail_level?: MinutesDetailLevel | null
}

/** In-progress background task of a meeting (`task` in `GET /api/meetings/{id}`). */
export interface MeetingTask {
  kind: 'live_refine' | 'retranscribe' | 'regenerate' | 'import' | 'minutes'
  stage: 'transcribing' | 'reclustering' | 'minutes' | null
  version: number | null
  started_at: string
}
