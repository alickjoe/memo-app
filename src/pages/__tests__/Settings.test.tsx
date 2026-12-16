import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import { render, screen, fireEvent, waitFor, within } from '@testing-library/react'
import { MemoryRouter } from 'react-router-dom'
import { mockFetchRoutes } from '../../tests/helpers'

const { changeLanguageMock } = vi.hoisted(() => ({ changeLanguageMock: vi.fn() }))

vi.mock('../../i18n/config', () => ({
  default: { language: 'en', changeLanguage: changeLanguageMock },
}))

import Settings from '../Settings'

const devices = [
  { id: 'loop-1', name: 'Speakers (Loopback)', is_loopback: true },
  { id: 'mic-1', name: 'Microphone Array', is_loopback: false },
]

const energyEngineStatus = {
  backend: 'rust',
  vad_engine: 'energy',
  vad_error: null,
  diarization_available: null,
  diarization_error: null,
  diarization_enabled: true,
}

const sileroEngineStatus = {
  backend: 'rust',
  vad_engine: 'silero',
  vad_error: null,
  diarization_available: true,
  diarization_error: null,
  diarization_enabled: true,
}

function renderSettings() {
  return render(
    <MemoryRouter initialEntries={['/settings']}>
      <Settings />
    </MemoryRouter>,
  )
}

function findSection(text: string): HTMLElement {
  const section = [...document.querySelectorAll('section')].find((el) =>
    el.textContent?.includes(text),
  )
  if (!section) throw new Error(`section with "${text}" not found`)
  return section
}

describe('Settings Page', () => {
  beforeEach(() => {
    changeLanguageMock.mockClear()
    mockFetchRoutes((url) => {
      if (url.endsWith('/api/settings')) {
        return { ui_language: 'en', stt_api_key: 'sk-123', stt_model: 'whisper-large-v3' }
      }
      if (url.endsWith('/api/audio/devices')) return { devices }
      if (url.endsWith('/api/system/engine-status')) return energyEngineStatus
      return {}
    })
  })

  afterEach(() => {
    vi.useRealTimers()
  })

  it('renders all configuration sections', async () => {
    renderSettings()

    expect(screen.getByText('settings.title')).toBeInTheDocument()
    expect(await screen.findByDisplayValue('sk-123')).toBeInTheDocument()
    expect(screen.getByText('settings.sttConfig')).toBeInTheDocument()
    expect(screen.getByText('settings.llmConfig')).toBeInTheDocument()
    expect(screen.getByText('settings.audioDevices')).toBeInTheDocument()
    expect(screen.getByText('settings.recordingDefaults')).toBeInTheDocument()
    expect(screen.getByText('settings.vadEngine')).toBeInTheDocument()
    expect(screen.getAllByText('settings.uiLanguage').length).toBeGreaterThan(0)
    expect(screen.getByText('common.save')).toBeInTheDocument()
  })

  it('loads persisted settings into the form', async () => {
    renderSettings()

    expect(await screen.findByDisplayValue('sk-123')).toBeInTheDocument()
    expect(screen.getByDisplayValue('whisper-large-v3')).toBeInTheDocument()
  })

  it('syncs i18n language with persisted ui_language', async () => {
    mockFetchRoutes((url) => {
      if (url.endsWith('/api/settings')) return { ui_language: 'zh' }
      if (url.endsWith('/api/audio/devices')) return { devices }
      if (url.endsWith('/api/system/engine-status')) return energyEngineStatus
      return {}
    })

    renderSettings()
    await screen.findByText('settings.vadEngine')

    expect(changeLanguageMock).toHaveBeenCalledWith('zh')
  })

  it('filters loopback devices out of the input device select', async () => {
    renderSettings()
    await screen.findByText('settings.audioDevices')

    const audioSection = findSection('settings.audioDescription')
    const selects = audioSection.querySelectorAll('select')
    expect(selects.length).toBe(2)

    // 输出设备：包含 loopback 设备（findByRole 等待设备列表异步加载完成）
    const outputSelect = within(selects[0] as HTMLElement)
    expect(await outputSelect.findByRole('option', { name: 'Speakers (Loopback)' })).toBeInTheDocument()
    expect(outputSelect.getByRole('option', { name: 'Microphone Array' })).toBeInTheDocument()

    // 输入设备：过滤掉 loopback
    const inputSelect = within(selects[1] as HTMLElement)
    expect(inputSelect.queryByText('Speakers (Loopback)')).not.toBeInTheDocument()
    expect(await inputSelect.findByRole('option', { name: 'Microphone Array' })).toBeInTheDocument()
  })

  it('shows energy VAD with degraded reason when the Silero model failed to load', async () => {
    mockFetchRoutes((url) => {
      if (url.endsWith('/api/settings')) return { ui_language: 'en' }
      if (url.endsWith('/api/audio/devices')) return { devices }
      if (url.endsWith('/api/system/engine-status')) {
        return { ...energyEngineStatus, vad_error: 'model file not found' }
      }
      return {}
    })

    renderSettings()

    expect(await screen.findByText('settings.vadEnergy')).toBeInTheDocument()
    expect(screen.queryByText('settings.vadSilero')).not.toBeInTheDocument()
    expect(screen.getByText(/model file not found/)).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: /install/i })).not.toBeInTheDocument()
  })

  it('shows Silero VAD and available voiceprint engine (bundled models)', async () => {
    mockFetchRoutes((url) => {
      if (url.endsWith('/api/settings')) return { ui_language: 'en' }
      if (url.endsWith('/api/audio/devices')) return { devices }
      if (url.endsWith('/api/system/engine-status')) return sileroEngineStatus
      return {}
    })

    renderSettings()

    expect(await screen.findByText('settings.vadSilero')).toBeInTheDocument()
    expect(screen.getByText('settings.speakerIdStatusAvailable')).toBeInTheDocument()
  })

  it('shows voiceprint engine error when unavailable', async () => {
    mockFetchRoutes((url) => {
      if (url.endsWith('/api/settings')) return { ui_language: 'en' }
      if (url.endsWith('/api/audio/devices')) return { devices }
      if (url.endsWith('/api/system/engine-status')) {
        return { ...sileroEngineStatus, diarization_available: false, diarization_error: 'onnx load failed' }
      }
      return {}
    })

    renderSettings()

    expect(await screen.findByText('settings.speakerIdStatusUnavailable (onnx load failed)')).toBeInTheDocument()
  })
  it('saves settings with PUT and shows saved indicator', async () => {
    renderSettings()

    const modelInput = await screen.findByDisplayValue('whisper-large-v3')
    fireEvent.change(modelInput, { target: { value: 'whisper-tiny' } })

    fireEvent.click(screen.getByText('common.save'))

    await waitFor(() => {
      const fetchMock = vi.mocked(global.fetch)
      const putCall = fetchMock.mock.calls.find(
        ([input, init]) =>
          typeof input === 'string' && input.endsWith('/api/settings') && init?.method === 'PUT',
      )
      expect(putCall).toBeDefined()
      const body = JSON.parse((putCall![1] as RequestInit).body as string)
      expect(body.stt_model).toBe('whisper-tiny')
    })
    expect(await screen.findByText('common.saved')).toBeInTheDocument()
  })

  it('saves the minutes detail level (default detailed)', async () => {
    renderSettings()
    await screen.findByDisplayValue('whisper-large-v3')
    const select = screen.getByLabelText('settings.minutesDetail') as HTMLSelectElement
    expect(select.value).toBe('detailed')
    fireEvent.change(select, { target: { value: 'concise' } })
    fireEvent.click(screen.getByText('common.save'))
    await waitFor(() => {
      const putCall = vi.mocked(global.fetch).mock.calls.find(
        ([input, init]) => typeof input === 'string' && input.endsWith('/api/settings') && init?.method === 'PUT',
      )
      expect(JSON.parse((putCall![1] as RequestInit).body as string).llm_minutes_detail).toBe('concise')
    })
  })

  it('syncs llm output language when ui language changes', async () => {
    renderSettings()
    await screen.findByText('settings.uiLanguageDescription')

    const allSelects = document.querySelectorAll('select')
    const uiLangSelect = allSelects[allSelects.length - 1] as HTMLSelectElement
    const llmOutputSelect = allSelects[1] as HTMLSelectElement

    fireEvent.change(uiLangSelect, { target: { value: 'zh' } })

    expect(changeLanguageMock).toHaveBeenCalledWith('zh')
    expect(uiLangSelect.value).toBe('zh')
    expect(llmOutputSelect.value).toBe('zh')
  })
})
