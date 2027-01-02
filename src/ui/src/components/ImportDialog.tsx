import { useEffect, useState } from 'react'
import type { UnlistenFn } from '@tauri-apps/api/event'
import {
  importRecipe,
  onFetchProgress,
  previewRecipe,
  reportUiError,
  type RecipePreview,
} from '../api/apps'

type Props = {
  onClose: () => void
  onImported: () => void
}

export function ImportDialog({ onClose, onImported }: Props) {
  const [url, setUrl] = useState('')
  const [preview, setPreview] = useState<RecipePreview | null>(null)
  const [selectedMethodId, setSelectedMethodId] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [fetchPercent, setFetchPercent] = useState<number | null>(null)
  const [error, setError] = useState<string | null>(null)

  useEffect(() => {
    let disposed = false
    let unlisten: UnlistenFn | undefined
    onFetchProgress((event) => {
      if (!disposed) setFetchPercent(event.percent)
    })
      .then((fn) => {
        if (disposed) fn()
        else unlisten = fn
      })
      .catch((err) => reportUiError('subscribe to fetch progress', err))
    return () => {
      disposed = true
      void unlisten?.()
    }
  }, [])

  useEffect(() => {
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && !busy) onClose()
    }
    window.addEventListener('keydown', handleKeyDown)
    return () => window.removeEventListener('keydown', handleKeyDown)
  }, [busy, onClose])

  async function handlePreview() {
    const value = url.trim()
    if (!value) {
      setError('Enter a GitHub repository URL.')
      return
    }
    setBusy(true)
    setFetchPercent(null)
    setError(null)
    setPreview(null)
    setSelectedMethodId(null)
    try {
      const next = await previewRecipe(value)
      setPreview(next)
      setSelectedMethodId(next.methodOptions[0]?.id ?? null)
    } catch (err) {
      reportUiError('preview recipe', err)
      setError(String(err))
    } finally {
      setBusy(false)
      setFetchPercent(null)
    }
  }

  async function handleImport() {
    if (!preview) return
    setBusy(true)
    setFetchPercent(null)
    setError(null)
    try {
      await importRecipe(preview.sourceUrl, preview.sha256, selectedMethodId)
      onImported()
      onClose()
    } catch (err) {
      reportUiError('import recipe', err)
      setError(String(err))
      setBusy(false)
      setFetchPercent(null)
    }
  }

  const methods = preview?.recipe.methods ?? []
  const draft = preview?.recipe.draft ?? false
  const [os, arch] = preview ? preview.platform.split('-') : ['', '']
  const currentMethod =
    methods.find((method) => method.id === selectedMethodId) ??
    methods.find(
      (method) => method.when.os.includes(os) && method.when.arch.includes(arch),
    )
  const currentAsset =
    currentMethod?.label ??
    currentMethod?.source?.asset[preview?.platform ?? ''] ??
    null
  const currentService = currentMethod?.service ?? null
  const canImport = Boolean(
    preview && !preview.unusable && !preview.conflict && !busy,
  )

  return (
    <div
      className="import-backdrop"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget && !busy) onClose()
      }}
    >
      <section
        className="import-dialog"
        role="dialog"
        aria-modal="true"
        aria-label="Import application"
      >
        <header className="import-header">
          <h2 className="import-title">Import application</h2>
          <button
            type="button"
            className="icon-button"
            aria-label="Close import dialog"
            disabled={busy}
            onClick={onClose}
          >
            ✕
          </button>
        </header>

        <p className="detail-description">
          Paste a GitHub repository URL.
        </p>

        <div className="import-row">
          <input
            className="popover-input"
            type="text"
            placeholder="https://github.com/owner/repo"
            value={url}
            disabled={busy}
            onChange={(event) => {
              setUrl(event.target.value)
              setPreview(null)
              setSelectedMethodId(null)
              setError(null)
            }}
            onKeyDown={(event) => {
              if (event.key === 'Enter' && !busy) void handlePreview()
            }}
          />
          <button
            type="button"
            className="popover-button popover-button--primary"
            disabled={busy || !url.trim()}
            onClick={() => void handlePreview()}
          >
            {busy && !preview ? 'Fetching…' : 'Fetch'}
          </button>
        </div>

        {error && (
          <p className="popover-error" role="alert">
            {error}
          </p>
        )}

        {busy && (
          <div className="install-progress import-progress" role="status">
            <div className="install-progress-head">
              <span className="install-progress-stage">
                {preview ? 'Adding…' : 'Fetching…'}
              </span>
              {fetchPercent !== null && (
                <span className="install-progress-percent">
                  {fetchPercent}%
                </span>
              )}
            </div>
            <div className="install-progress-track">
              <div
                className={`install-progress-bar${
                  fetchPercent === null
                    ? ' install-progress-bar--indeterminate'
                    : ''
                }`}
                style={
                  fetchPercent === null
                    ? undefined
                    : { width: `${fetchPercent}%` }
                }
              />
            </div>
          </div>
        )}

        {preview && (
          <div className="preview-section">
            <h3 className="preview-name">{preview.recipe.name}</h3>
            <p className="preview-description">{preview.recipe.description}</p>
            <p className="preview-warning">
              Inferred recipe · unverified. Built from repository metadata and
              not smoke-verified; if the inferred start command is missing or
              fails after install, configure and test one manually.
            </p>

            <dl className="preview-grid">
              <dt>Source</dt>
              <dd className="preview-mono">{preview.sourceUrl}</dd>
              <dt>Checksum</dt>
              <dd className="preview-mono">{preview.sha256.slice(0, 16)}…</dd>
              <dt>This machine</dt>
              <dd className="preview-mono">{preview.platform}</dd>
              <dt>Platforms</dt>
              <dd>
                {preview.detectedPlatforms.length
                  ? preview.detectedPlatforms.join(', ')
                  : '—'}
              </dd>
              <dt>Type</dt>
              <dd>
                {draft
                  ? 'Draft · no install method'
                  : `${currentMethod?.kind ?? methods[0]?.kind ?? 'release'} · ${methods.length} platform${methods.length === 1 ? '' : 's'}`}
              </dd>
              {preview.methodOptions.length > 0 && (
                <>
                  <dt>Install method</dt>
                  <dd>
                    <select
                      className="popover-input"
                      aria-label="Install method"
                      value={selectedMethodId ?? ''}
                      disabled={busy}
                      onChange={(event) =>
                        setSelectedMethodId(event.target.value || null)
                      }
                    >
                      {preview.methodOptions.map((option) => (
                        <option key={option.id} value={option.id}>
                          {option.tier} · {option.label}
                        </option>
                      ))}
                    </select>
                  </dd>
                </>
              )}
              {!draft && (
                <>
                  <dt>Asset ({preview.platform})</dt>
                  <dd className="preview-mono">{currentAsset ?? '—'}</dd>
                  <dt>Start command</dt>
                  <dd className="preview-mono">
                    {currentService?.command.length
                      ? currentService.command.join(' ')
                      : 'Not inferred — configure and test one after install'}
                  </dd>
                </>
              )}
            </dl>

            {preview.unusable && preview.hint && (
              <p className="preview-warning preview-blocked">{preview.hint}</p>
            )}
            {preview.conflict && (
              <p className="preview-warning preview-blocked">
                This app is already in your catalog. See the note below for what to do.
              </p>
            )}
            {preview.warnings.map((warning) => (
              <p key={warning} className="preview-warning">
                {warning}
              </p>
            ))}
          </div>
        )}

        <div className="import-actions">
          <button
            type="button"
            className="popover-button"
            disabled={busy}
            onClick={onClose}
          >
            Cancel
          </button>
          <button
            type="button"
            className="popover-button popover-button--primary"
            disabled={!canImport}
            onClick={() => void handleImport()}
          >
            {busy && preview ? 'Adding…' : 'Add to catalog'}
          </button>
        </div>
      </section>
    </div>
  )
}
