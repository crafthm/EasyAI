import type { AppSummary, LifecycleState } from './api/apps'

/** Progress summary shown while an app is installing. */
export type InstallProgress = {
  stage: string
  detail: string
  percent: number | null
}

/** One-line label for a running job, e.g. "Downloading 52%" or "Extracting". */
export function progressLabel(progress: InstallProgress | undefined): string | null {
  if (!progress) return null
  if (progress.percent !== null) {
    return `${progress.stage} ${progress.percent}%`
  }
  return progress.stage
}

const STATE_LABEL: Record<LifecycleState, string> = {
  not_installed: 'Not installed',
  installing: 'Installing',
  stopped: 'Stopped',
  starting: 'Starting',
  running: 'Running',
  stopping: 'Stopping',
  failed: 'Failed',
  uninstalling: 'Uninstalling',
}

export function lifecycleLabel(
  app: Pick<AppSummary, 'state' | 'managed'>,
): string {
  if (app.state === 'running' && !app.managed) {
    return 'Running (external)'
  }
  return STATE_LABEL[app.state]
}

export type PrimaryAction = {
  label: string
  disabled: boolean
}

export function primaryAction(
  app: Pick<AppSummary, 'state' | 'managed' | 'draft' | 'startable'>,
): PrimaryAction {
  if (app.draft) {
    return { label: 'No install method', disabled: true }
  }
  switch (app.state) {
    case 'not_installed':
      return { label: 'Install', disabled: false }
    case 'stopped':
      // An app without a verified start contract must be configured first;
      // pressing Start would only run a one-shot CLI and fail.
      return app.startable
        ? { label: 'Start', disabled: false }
        : { label: 'Configure start command', disabled: false }
    case 'running':
      return app.managed
        ? { label: 'Stop', disabled: false }
        : { label: 'Running externally', disabled: true }
    case 'installing':
      return { label: 'Installing…', disabled: true }
    case 'starting':
      return { label: 'Starting…', disabled: true }
    case 'stopping':
      return { label: 'Stopping…', disabled: true }
    case 'uninstalling':
      return { label: 'Uninstalling…', disabled: true }
    case 'failed':
      return { label: 'Failed', disabled: true }
  }
}