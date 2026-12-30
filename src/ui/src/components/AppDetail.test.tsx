import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { AppDetail } from './AppDetail'
import { getAppDetail, saveStartCommand } from '../api/apps'
import type { AppDetail as AppDetailData } from '../api/apps'

vi.mock('../api/apps', () => ({
  discoverUsage: vi.fn(async () => []),
  getAppDetail: vi.fn(),
  getJobLog: vi.fn(async () => ''),
  getUpdateStatus: vi.fn(async () => null),
  getUsageReport: vi.fn(async () => null),
  listJobs: vi.fn(async () => []),
  onAppState: vi.fn(async () => () => {}),
  onJobFinished: vi.fn(async () => () => {}),
  onJobLog: vi.fn(async () => () => {}),
  onUpdateAvailable: vi.fn(async () => () => {}),
  openLocalUrl: vi.fn(async () => {}),
  openUrl: vi.fn(async () => {}),
  reinferUsage: vi.fn(async () => {}),
  removeApp: vi.fn(async () => {}),
  reportUiError: vi.fn(),
  runUsageCheck: vi.fn(async () => null),
  saveStartCommand: vi.fn(async () => {}),
  uninstallApp: vi.fn(async () => {}),
  uninstallPreview: vi.fn(async () => ({})),
}))

const startReason =
  'No verified long-running start command. Detect one from the installed executable or enter one in the Start command field.'

const detail: AppDetailData = {
  id: 'yetone-magpie',
  name: 'magpie',
  description: '',
  glyph: 'M',
  color: '#000000',
  draft: false,
  state: 'stopped',
  version: '0.1.7942',
  managed: true,
  sourceUrl: 'https://github.com/yetone/magpie',
  methodId: 'readme-script-https-usemagpie-ai-install-sh',
  methodKind: 'script',
  startable: false,
  startReason,
  installDir: '/home/user/.local/share/easyai/apps/yetone-magpie',
  method: 'script',
  appimage: false,
  healthOk: false,
  healthMonitored: false,
  provenanceJson: null,
  bomPath: null,
  usage: null,
  startCommand: null,
}

function renderDetail() {
  const onCatalogChanged = vi.fn()
  render(
    <AppDetail
      appId={detail.id}
      onClose={vi.fn()}
      onCatalogChanged={onCatalogChanged}
      onPrimaryAction={vi.fn()}
      onUpgrade={vi.fn()}
    />,
  )
  return onCatalogChanged
}

function disabled(name: string): boolean {
  return (screen.getByRole('button', { name }) as HTMLButtonElement).disabled
}

beforeEach(() => {
  vi.clearAllMocks()
  vi.mocked(getAppDetail).mockReset()
  vi.mocked(getAppDetail).mockResolvedValue(detail)
})

afterEach(cleanup)

describe('unstartable apps', () => {
  it('shows the reason and offers a working start-command editor', async () => {
    renderDetail()

    expect(await screen.findByText(startReason)).toBeTruthy()
    expect(disabled('Start')).toBe(true)
    expect(disabled('Configure')).toBe(false)

    fireEvent.click(screen.getByRole('button', { name: 'Configure' }))
    expect(screen.getByRole('textbox', { name: 'Start command' })).toBeTruthy()
    // The script was installed by a script; do not imply EasyAI must launch it.
    expect(screen.getByText(/Prefer the app's own launcher/)).toBeTruthy()
  })

  it('saves a manually entered command and enables Start', async () => {
    const configured: AppDetailData = {
      ...detail,
      startable: true,
      startReason: null,
      startCommand: ['/opt/my app/magpie', 'serve', '--port', '8080'],
    }
    vi.mocked(getAppDetail)
      .mockResolvedValueOnce(detail)
      .mockResolvedValueOnce(configured)
    const onCatalogChanged = renderDetail()

    await screen.findByText(startReason)
    fireEvent.click(screen.getByRole('button', { name: 'Configure' }))
    fireEvent.change(screen.getByRole('textbox', { name: 'Start command' }), {
      target: { value: '"/opt/my app/magpie" serve --port 8080' },
    })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))

    await waitFor(() =>
      expect(saveStartCommand).toHaveBeenCalledWith(detail.id, [
        '/opt/my app/magpie',
        'serve',
        '--port',
        '8080',
      ]),
    )
    await waitFor(() => expect(onCatalogChanged).toHaveBeenCalled())
    expect(disabled('Start')).toBe(false)
    expect(screen.queryByText(startReason)).toBeNull()
    expect(screen.queryByRole('textbox', { name: 'Start command' })).toBeNull()
  })

  it('prefills a saved command and lets an empty value clear the override', async () => {
    vi.mocked(getAppDetail).mockResolvedValue({
      ...detail,
      startable: true,
      startReason: null,
      startCommand: ['/opt/my app/magpie', 'serve'],
    })
    renderDetail()

    await screen.findByRole('button', { name: 'Start' })
    fireEvent.click(screen.getByRole('button', { name: 'Configure' }))
    const input = screen.getByRole('textbox', {
      name: 'Start command',
    }) as HTMLInputElement
    expect(input.value).toBe('"/opt/my app/magpie" serve')

    fireEvent.change(input, { target: { value: '' } })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() =>
      expect(saveStartCommand).toHaveBeenCalledWith(detail.id, []),
    )
  })

  it('keeps Configure disabled until the app is installed', async () => {
    vi.mocked(getAppDetail).mockResolvedValue({
      ...detail,
      state: 'not_installed',
      startReason: 'Install the app before configuring a start command.',
    })
    renderDetail()

    await screen.findByRole('button', { name: 'Install' })
    expect(disabled('Configure')).toBe(true)
    expect(screen.queryByText(startReason)).toBeNull()
  })
})
