import { useTranslation } from 'react-i18next'
import type { Minutes } from '../types/minutes'

interface MinutesProps {
  minutes: Minutes
}

function BulletSection({ title, items }: { title: string; items?: string[] }) {
  if (!items || items.length === 0) return null
  return (
    <section className="bg-white rounded-lg border border-gray-200 p-5">
      <h2 className="text-sm font-semibold text-gray-700 mb-3">{title}</h2>
      <ul className="space-y-2">
        {items.map((item, idx) => (
          <li key={idx} className="flex gap-2 text-sm text-gray-600">
            <span className="text-primary-500 mt-0.5">&bull;</span>
            <span>{item}</span>
          </li>
        ))}
      </ul>
    </section>
  )
}

/** 纪要标题语言：优先用生成时记录的输出语言；历史行无 language 时按内容启发式判断 */
function resolveMinutesLng(minutes: MinutesProps['minutes'], defaultLng: string): string {
  if (minutes.language === 'zh' || minutes.language === 'en') return minutes.language
  const text = `${minutes.summary}${minutes.next_steps}`
  const cjk = (text.match(/[\u4e00-\u9fff]/g) || []).length
  if (cjk > 20) return 'zh'
  if (text.trim().length > 0 && cjk === 0) return 'en'
  return defaultLng
}

export default function MinutesPanel({ minutes }: MinutesProps) {
  const { t, i18n } = useTranslation()
  const lng = resolveMinutesLng(minutes, i18n.language || 'en')
  const h = (key: string) => t(key, { lng })
  const sep = lng === 'zh' ? '：' : ': '
  return (
    <div className="max-w-3xl mx-auto space-y-6">
      {/* Summary */}
      <section className="bg-white rounded-lg border border-gray-200 p-5">
        <h2 className="text-sm font-semibold text-gray-700 mb-3">{h('minutes.summary')}</h2>
        <p className="text-sm text-gray-600 leading-relaxed whitespace-pre-wrap">
          {minutes.summary}
        </p>
      </section>

      {/* Key Discussion Points */}
      <section className="bg-white rounded-lg border border-gray-200 p-5">
        <h2 className="text-sm font-semibold text-gray-700 mb-3">{h('minutes.keyPoints')}</h2>
        <ul className="space-y-2">
          {minutes.key_points.map((point, idx) => (
            <li key={idx} className="flex gap-2 text-sm text-gray-600">
              <span className="text-primary-500 mt-0.5">&bull;</span>
              <span>{point}</span>
            </li>
          ))}
        </ul>
      </section>

      {/* 详细档新增板块：内容为空时不渲染（历史纪要与简洁/标准档显示不变） */}
      {minutes.topics && minutes.topics.length > 0 && (
        <section className="bg-white rounded-lg border border-gray-200 p-5">
          <h2 className="text-sm font-semibold text-gray-700 mb-3">{h('minutes.topics')}</h2>
          <div className="space-y-4">
            {minutes.topics.map((topic, idx) => (
              <div key={idx} className="text-sm text-gray-600 space-y-1">
                <h3 className="font-medium text-gray-800">{topic.title}</h3>
                {topic.background && (
                  <p><span className="text-gray-400">{h('minutes.topicBackground')}{sep}</span>{topic.background}</p>
                )}
                {topic.discussion && (
                  <p><span className="text-gray-400">{h('minutes.topicDiscussion')}{sep}</span>{topic.discussion}</p>
                )}
                {topic.conclusion && (
                  <p><span className="text-gray-400">{h('minutes.topicConclusion')}{sep}</span>{topic.conclusion}</p>
                )}
              </div>
            ))}
          </div>
        </section>
      )}
      <BulletSection title={h('minutes.decisions')} items={minutes.decisions} />
      <BulletSection title={h('minutes.keyFigures')} items={minutes.key_figures} />

      {/* Action Items */}
      <section className="bg-white rounded-lg border border-gray-200 p-5">
        <h2 className="text-sm font-semibold text-gray-700 mb-3">{h('minutes.actionItems')}</h2>
        <ul className="space-y-2">
          {minutes.action_items.map((item, idx) => (
            <li key={idx} className="flex items-center gap-2 text-sm text-gray-600">
              <input type="checkbox" className="rounded border-gray-300" />
              <span>{item}</span>
            </li>
          ))}
        </ul>
      </section>

      <BulletSection title={h('minutes.openQuestions')} items={minutes.open_questions} />

      {/* Next Steps */}
      <section className="bg-white rounded-lg border border-gray-200 p-5">
        <h2 className="text-sm font-semibold text-gray-700 mb-3">{h('minutes.nextSteps')}</h2>
        <p className="text-sm text-gray-600 leading-relaxed whitespace-pre-wrap">
          {minutes.next_steps}
        </p>
      </section>
    </div>
  )
}
