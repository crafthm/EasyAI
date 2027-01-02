import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { AppDetail } from './AppDetail'
import { getAppDetail, reinferUsage, uninstallPreview } from '../api/apps'
import type { AppDetail as AppDetailData, Usage } from '../api/apps'

vi.mock('../api/apps', () => ({
  detectStartCommands: vi.fn(async () => []),
  discoverUsage: vi.fn(async () => []),
  getAppDetail: vi.fn(),
  getContainerDiagnostics: vi.fn(async () => ({
    runtime: 'docker',
    container: 'easyai-demo',
    status: 'running',
    running: true,
    logs: 'hello from container',
    diagnosis: 'Container is running.',
  })),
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
  testStartCommand: vi.fn(async () => ({ ok: true, status: 0, output: '', reason: '' })),
  uninstallApp: vi.fn(async () => {}),
  uninstallPreview: vi.fn(async () => ({
    paths: [],
    keepPaths: [],
    package: null,
    container: null,
    image: null,
    volumes: [],
    manualUninstall: null,
    needsElevation: false,
  })),
}))

const startReason =
  'No verified long-running start command. This may be a command-line tool; Re-analyze to detect its usage and see the commands in Use.'

const usage: Usage = {
  ui_url: null,
  website: null,
  api: null,
  docs_url: null,
  cli: [
    { id: 'cli-usage', label: 'Usage', command: 'magpie [OPTIONS] <COMMAND>', description: null },
    { id: 'cli-serve', label: 'serve', command: 'magpie serve', description: null },
    { id: 'cli-command-help', label: 'Command help', command: 'magpie --help', description: null },
  ],
  launch: null,
  inferred: true,
  source: 'installed-help',
  confidence: 'medium',
  notes: null,
}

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
  inferred: false,
  unverified: false,
  methodId: 'readme-script-https-usemagpie-ai-install-sh',
  methodKind: 'script',
  startable: false,
  startReason,
  verificationScopes: ['linux-x86_64 / ubuntu:24.04 / release'],
  verificationStale: null,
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

describe('CLI usage guidance', () => {
  it('shows the start reason and a Re-analyze action instead of a start-command editor', async () => {
    renderDetail()

    expect(await screen.findByText(startReason)).toBeTruthy()
    expect(disabled('Start')).toBe(true)
    expect(screen.queryByRole('button', { name: 'Configure' })).toBeNull()
    expect(screen.queryByRole('textbox', { name: 'Start command' })).toBeNull()
    expect(screen.getByText(/No usage detected yet/)).toBeTruthy()
    expect(
      screen.getByRole('button', { name: 'Analyze' }).getAttribute('title'),
    ).toContain('--help')
  })

  it('fills the USE section with detected commands after Re-analyze', async () => {
    vi.mocked(getAppDetail)
      .mockResolvedValueOnce(detail)
      .mockResolvedValueOnce({ ...detail, usage })
    renderDetail()

    await screen.findByText(/No usage detected yet/)
    fireEvent.click(screen.getByRole('button', { name: 'Analyze' }))

    await waitFor(() => expect(reinferUsage).toHaveBeenCalledWith(detail.id))
    expect(await screen.findByText('magpie --help')).toBeTruthy()
    expect(screen.getByText('magpie [OPTIONS] <COMMAND>')).toBeTruthy()
    expect(screen.getByText('Command help')).toBeTruthy()
    expect(screen.getByText('Inferred')).toBeTruthy()
    expect(screen.queryByText(/No usage detected yet/)).toBeNull()
  })

  it('renders copyable CLI rows from the catalog', async () => {
    vi.mocked(getAppDetail).mockResolvedValue({ ...detail, usage })
    renderDetail()

    expect(await screen.findByText('magpie serve')).toBeTruthy()
    expect(screen.getAllByRole('button', { name: 'Copy' })).toHaveLength(3)
  })

  it('keeps USE hidden until the app is installed', async () => {
    vi.mocked(getAppDetail).mockResolvedValue({
      ...detail,
      state: 'not_installed',
      startReason: 'Install the app before inspecting its usage.',
    })
    renderDetail()

    await screen.findByRole('button', { name: 'Install' })
    expect(screen.queryByRole('button', { name: 'Analyze' })).toBeNull()
    expect(screen.queryByText(startReason)).toBeNull()
  })
})

describe('Smoke verification badge', () => {
  it('shows verified scopes from recipe metadata', async () => {
    renderDetail()
    expect(
      await screen.findByText('linux-x86_64 / ubuntu:24.04 / release'),
    ).toBeTruthy()
  })

  it('warns when nightly drift marked the recipe stale', async () => {
    vi.mocked(getAppDetail).mockResolvedValue({
      ...detail,
      verificationStale: 'Smoke verification stale since 2026-12-31: nightly live smoke failed',
    })
    renderDetail()
    expect(await screen.findByText('Stale')).toBeTruthy()
    expect(
      screen.getByText(/nightly live smoke failed/),
    ).toBeTruthy()
  })
})

describe('Inferred long-tail recipes', () => {
  it('marks imported recipes inferred and unverified and offers manual start configuration', async () => {
    const { detectStartCommands, saveStartCommand, testStartCommand } = await import(
      '../api/apps'
    )
    vi.mocked(detectStartCommands).mockResolvedValue([
      {
        command: ['magpie', 'serve'],
        health: { type: 'process' },
        detach: 'foreground',
        confidence: 'medium',
        reason: 'help output',
        stopCommand: null,
      },
    ])
    vi.mocked(getAppDetail)
      .mockResolvedValueOnce({
        ...detail,
        inferred: true,
        unverified: true,
        verificationScopes: [],
      })
      .mockResolvedValueOnce({
        ...detail,
        inferred: true,
        unverified: false,
        startable: true,
        startReason: null,
      })
    renderDetail()

    expect(await screen.findByText(/Inferred recipe · unverified/)).toBeTruthy()
    expect(screen.getAllByText('Inferred').length).toBeGreaterThan(0)
    expect(screen.getByText('Unverified')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Configure start command' }))
    expect(await screen.findByRole('button', { name: 'magpie serve' })).toBeTruthy()
    const input = screen.getByRole('textbox', { name: 'Start command' }) as HTMLInputElement
    fireEvent.change(input, { target: { value: 'magpie serve --port 8080' } })
    fireEvent.click(screen.getByRole('button', { name: 'Test' }))
    await waitFor(() =>
      expect(testStartCommand).toHaveBeenCalledWith(detail.id, [
        'magpie',
        'serve',
        '--port',
        '8080',
      ]),
    )
    expect(await screen.findByText('Start command verified.')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() =>
      expect(saveStartCommand).toHaveBeenCalledWith(detail.id, [
        'magpie',
        'serve',
        '--port',
        '8080',
      ]),
    )
  })

describe('container diagnostics', () => {
  it('loads and shows container status and logs', async () => {
    vi.mocked(getAppDetail).mockResolvedValue({
      ...detail,
      methodKind: 'container',
      method: 'container',
    })
    renderDetail()

    const button = await screen.findByRole('button', {
      name: 'Container diagnostics',
    })
    fireEvent.click(button)

    expect(await screen.findByText('hello from container')).toBeTruthy()
    expect(screen.getByText('easyai-demo')).toBeTruthy()
  })
})


describe('manual uninstall preview', () => {
  it('shows manual uninstall and elevation requirements before confirming', async () => {
    vi.mocked(uninstallPreview).mockResolvedValue({
      paths: [],
      keepPaths: [],
      package: null,
      container: null,
      image: null,
      volumes: [],
      manualUninstall: "Uninstalling 'dmg' packages is manual.",
      needsElevation: true,
    })
    const confirm = vi.spyOn(window, 'confirm').mockReturnValue(false)
    renderDetail()

    fireEvent.click(await screen.findByRole('button', { name: 'Uninstall' }))
    await waitFor(() => expect(confirm).toHaveBeenCalled())
    const message = confirm.mock.calls[0][0] as string
    expect(message).toContain('Manual uninstall:')
    expect(message).toContain('Elevation: Required')
    confirm.mockRestore()
  })
})

})
