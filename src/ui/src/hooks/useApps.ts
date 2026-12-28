import { useCallback, useEffect, useState } from 'react'
import type { UnlistenFn } from '@tauri-apps/api/event'
import {
  installApp,
  listApps,
  onAppState,
  onJobFinished,
  onJobProgress,
  onUpdateAvailable,
  reportUiError,
  startApp,
  stopApp,
  type AppStateEvent,
  type AppSummary,
  type JobFinishedEvent,
  type JobProgressEvent,
  type UpdateAvailableEvent,
} from '../api/apps'

/** Latest progress reported by the backend for an app's running job. */
export type AppProgress = {
  jobId: number
  stage: string
  detail: string
  percent: number | null
}

export function useApps() {
  const [apps, setApps] = useState<AppSummary[]>([])
  const [progress, setProgress] = useState<Record<string, AppProgress>>({})
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState<string | null>(null)

  const refresh = useCallback(async () => {
    setError(null)
    try {
      setApps(await listApps())
    } catch (err) {
      setError(String(err))
    } finally {
      setLoading(false)
    }
  }, [])

  const handleAppState = useCallback((event: AppStateEvent) => {
    setApps((current) =>
      current.map((app) =>
        app.id === event.appId
          ? {
              ...app,
              state: event.state,
              version:
                event.version ??
                (event.state === 'not_installed' ? null : app.version),
              managed: event.managed,
            }
          : app,
      ),
    )
  }, [])

  const handleUpdateAvailable = useCallback((event: UpdateAvailableEvent) => {
    setApps((current) =>
      current.map((app) =>
        app.id === event.appId
          ? { ...app, updateAvailable: event.latestVersion }
          : app,
      ),
    )
  }, [])

  const handleJobProgress = useCallback((event: JobProgressEvent) => {
    setProgress((current) => ({
      ...current,
      [event.appId]: {
        jobId: event.jobId,
        stage: event.stage,
        detail: event.detail,
        percent: event.percent,
      },
    }))
  }, [])

  const handleJobFinished = useCallback((event: JobFinishedEvent) => {
    setProgress((current) => {
      const entry = current[event.appId]
      if (!entry || entry.jobId !== event.jobId) return current
      const next = { ...current }
      delete next[event.appId]
      return next
    })
  }, [])

  useEffect(() => {
    let disposed = false
    let unlisten: UnlistenFn | undefined
    let unlistenUpdate: UnlistenFn | undefined
    let unlistenProgress: UnlistenFn | undefined
    let unlistenFinished: UnlistenFn | undefined

    void (async () => {
      try {
        const next = await listApps()
        if (!disposed) {
          setApps(next)
          setError(null)
        }
      } catch (err) {
        if (!disposed) setError(String(err))
      } finally {
        if (!disposed) setLoading(false)
      }
    })()

    onAppState(handleAppState)
      .then((fn) => {
        if (disposed) fn()
        else unlisten = fn
      })
      .catch((err) => {
        if (!disposed) setError(String(err))
      })

    onUpdateAvailable(handleUpdateAvailable)
      .then((fn) => {
        if (disposed) fn()
        else unlistenUpdate = fn
      })
      .catch((err) => reportUiError('subscribe to update events', err))

    onJobProgress(handleJobProgress)
      .then((fn) => {
        if (disposed) fn()
        else unlistenProgress = fn
      })
      .catch((err) => reportUiError('subscribe to job progress', err))

    onJobFinished(handleJobFinished)
      .then((fn) => {
        if (disposed) fn()
        else unlistenFinished = fn
      })
      .catch((err) => reportUiError('subscribe to job completion', err))

    return () => {
      disposed = true
      unlisten?.()
      unlistenUpdate?.()
      unlistenProgress?.()
      unlistenFinished?.()
    }
  }, [
    handleAppState,
    handleUpdateAvailable,
    handleJobProgress,
    handleJobFinished,
  ])

  const run = useCallback(async (action: () => Promise<void>) => {
    setError(null)
    try {
      await action()
    } catch (err) {
      setError(String(err))
    }
  }, [])

  return {
    apps,
    progress,
    loading,
    error,
    refresh,
    dismissError: () => setError(null),
    install: async (
      appId: string,
      methodId: string | null,
      allowAdvanced: boolean,
      allowElevation: boolean,
      upgrade = false,
    ) => {
      setError(null)
      try {
        await installApp(appId, methodId, allowAdvanced, allowElevation, upgrade)
      } catch (err) {
        setError(String(err))
        throw err
      }
    },
    start: (appId: string) => run(() => startApp(appId)),
    stop: (appId: string) => run(() => stopApp(appId)),
  }
}