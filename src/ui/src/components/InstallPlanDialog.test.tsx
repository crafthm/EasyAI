import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { InstallPlanDialog } from './InstallPlanDialog'
import { appMethodOptions, planInstall } from '../api/apps'
import type {
  AppSummary,
  InstallOptions,
  InstallPlan,
  MethodOption,
} from '../api/apps'

vi.mock('../api/apps', () => ({
  appMethodOptions: vi.fn(),
  planInstall: vi.fn(),
  reportUiError: vi.fn(),
}))

const app: AppSummary = {
  id: 'yetone-magpie',
  name: 'magpie',
  description: '',
  glyph: 'M',
  color: '#000000',
  iconUrl: null,
  draft: false,
  state: 'not_installed',
  version: null,
  managed: false,
  sourceUrl: 'https://github.com/yetone/magpie',
  inferred: false,
  unverified: false,
  methodId: null,
  methodKind: null,
  startable: false,
  startReason: null,
  updateAvailable: null,
  verificationScopes: [],
  verificationStale: null,
}

const scriptMethod: MethodOption = {
  id: 'readme-script-https-usemagpie-ai-install-sh',
  kind: 'script',
  tier: 'T4',
  label: 'Install script · https://usemagpie.ai/install.sh',
  detail: 'script · readme-script-https-usemagpie-ai-install-sh',
  appimage: false,
  available: true,
  reason: null,
}

const plan: InstallPlan = {
  appId: app.id,
  methodId: scriptMethod.id,
  methodKind: 'script',
  tier: 'T4',
  score: 15,
  rationale: [`Selected method '${scriptMethod.id}' (script, T4) with score 15.`],
  rejected: [],
  estimatedSize: null,
  needsElevation: false,
  elevationCommands: [],
  advanced: true,
  existing: [],
  action: 'install',
}

const noMethodError =
  "No installation method is usable on this machine for 'yetone-magpie'. " +
  `${scriptMethod.id}: Advanced method is not enabled.`

function options(method: MethodOption = scriptMethod): InstallOptions {
  return { defaultMethodId: null, methods: [method] }
}

function renderDialog() {
  const install = vi.fn(async () => {})
  render(
    <InstallPlanDialog
      app={app}
      onClose={vi.fn()}
      onInstalled={vi.fn()}
      install={install}
    />,
  )
  return install
}

beforeEach(() => {
  vi.resetAllMocks()
  vi.mocked(appMethodOptions).mockResolvedValue(options())
})

afterEach(cleanup)

describe('advanced opt-in visibility', () => {
  it('stays visible when the plan fails with no usable method', async () => {
    vi.mocked(planInstall).mockRejectedValue(new Error(noMethodError))
    renderDialog()

    const alert = await screen.findByRole('alert')
    expect(alert.textContent).toContain('No installation method is usable')
    expect(alert.textContent).toContain('Advanced method is not enabled.')
    // The plan really is null: its details are not rendered.
    expect(screen.queryByText('Why this method')).toBeNull()

    expect(
      screen.getByRole('checkbox', { name: /Allow advanced methods/ }),
    ).toBeTruthy()
    expect(screen.getByRole('checkbox', { name: 'Allow elevation' })).toBeTruthy()
  })

  it('retries the plan and installs after opting in', async () => {
    vi.mocked(planInstall)
      .mockRejectedValueOnce(new Error(noMethodError))
      .mockResolvedValue(plan)
    const install = renderDialog()

    await screen.findByRole('alert')
    fireEvent.click(
      screen.getByRole('checkbox', { name: /Allow advanced methods/ }),
    )

    await waitFor(() => {
      expect(vi.mocked(planInstall)).toHaveBeenLastCalledWith(
        app.id,
        scriptMethod.id,
        true,
        false,
        false,
      )
    })
    const button = await screen.findByRole('button', { name: 'Install' })
    await waitFor(() => expect((button as HTMLButtonElement).disabled).toBe(false))
    fireEvent.click(button)
    await waitFor(() => {
      expect(install).toHaveBeenCalledWith(
        app.id,
        plan.methodId,
        true,
        false,
        false,
      )
    })
  })

  it('still hides the switches for an AppImage method', async () => {
    const appimage: MethodOption = {
      ...scriptMethod,
      id: 'appimage',
      appimage: true,
    }
    vi.mocked(appMethodOptions).mockResolvedValue(options(appimage))
    vi.mocked(planInstall).mockResolvedValue({ ...plan, methodId: appimage.id })
    renderDialog()

    expect(await screen.findByText('Why this method')).toBeTruthy()
    expect(
      screen.queryByRole('checkbox', { name: /Allow advanced methods/ }),
    ).toBeNull()
  })

  it('shows the elevated commands that will run', async () => {
    vi.mocked(planInstall).mockResolvedValue({
      ...plan,
      needsElevation: true,
      elevationCommands: ['sudo -n apt-get install -y demo'],
    })
    renderDialog()

    expect(await screen.findByText('Elevation commands')).toBeTruthy()
    expect(screen.getByText('sudo -n apt-get install -y demo')).toBeTruthy()
  })

})
