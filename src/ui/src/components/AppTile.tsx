import { useEffect, useState } from 'react'
import { loadAppIcon, type AppSummary } from '../api/apps'
import type { AppProgress } from '../hooks/useApps'
import { lifecycleLabel, progressLabel } from '../lifecycle'

type Props = {
  app: AppSummary
  progress?: AppProgress
  onOpen: (appId: string) => void
}

const ICON_ANALYSIS_SIZE = 256
const ICON_BACKGROUND_THRESHOLD = 220

// Icons often ship with large transparent or white margins (for example the
// BeefTV app-icon.svg), so scaling the raw image leaves the mark small inside
// a fixed tile. Crop those margins and let CSS fit the remaining mark.
function trimIconMargins(image: HTMLImageElement): string | null {
  try {
    const size = ICON_ANALYSIS_SIZE
    const canvas = document.createElement('canvas')
    canvas.width = size
    canvas.height = size
    const context = canvas.getContext('2d', { willReadFrequently: true })
    if (!context) return null

    const scale = Math.min(size / image.naturalWidth, size / image.naturalHeight)
    const width = image.naturalWidth * scale
    const height = image.naturalHeight * scale
    context.drawImage(image, (size - width) / 2, (size - height) / 2, width, height)

    const { data } = context.getImageData(0, 0, size, size)
    let minX = size
    let minY = size
    let maxX = -1
    let maxY = -1
    for (let y = 0; y < size; y += 1) {
      for (let x = 0; x < size; x += 1) {
        const index = (y * size + x) * 4
        if (data[index + 3] < 16) continue
        if (
          data[index] >= ICON_BACKGROUND_THRESHOLD &&
          data[index + 1] >= ICON_BACKGROUND_THRESHOLD &&
          data[index + 2] >= ICON_BACKGROUND_THRESHOLD
        ) {
          continue
        }
        if (x < minX) minX = x
        if (x > maxX) maxX = x
        if (y < minY) minY = y
        if (y > maxY) maxY = y
      }
    }
    if (maxX < 0) return null

    const cropWidth = maxX - minX + 1
    const cropHeight = maxY - minY + 1
    if (cropWidth >= size * 0.98 && cropHeight >= size * 0.98) return null

    const cropped = document.createElement('canvas')
    cropped.width = cropWidth
    cropped.height = cropHeight
    const croppedContext = cropped.getContext('2d')
    if (!croppedContext) return null
    croppedContext.drawImage(
      canvas,
      minX,
      minY,
      cropWidth,
      cropHeight,
      0,
      0,
      cropWidth,
      cropHeight,
    )
    return cropped.toDataURL('image/png')
  } catch {
    // Cross-origin images without CORS cannot be inspected; keep the original.
    return null
  }
}

export function AppTile({ app, progress, onOpen }: Props) {
  const state = lifecycleLabel(app)
  const installing = app.state === 'installing'
  const activeProgress = installing ? progress : undefined
  const shortLabel = progressLabel(activeProgress)
  const remoteLogo = app.iconUrl
  const [loaded, setLoaded] = useState<{
    source: string
    src: string
  } | null>(null)
  const [failed, setFailed] = useState<string | null>(null)
  const [processed, setProcessed] = useState<{
    source: string
    src: string
  } | null>(null)
  const logo = remoteLogo && failed !== remoteLogo ? remoteLogo : null
  const resolved = logo && loaded?.source === logo ? loaded.src : null
  const logoSrc = logo && processed?.source === logo ? processed.src : resolved
  const running = app.state === 'running'

  // The webview has no proxy of its own, so remote icons are fetched through
  // the backend and handed back as data URLs.
  useEffect(() => {
    if (!remoteLogo) return
    let cancelled = false
    loadAppIcon(app.id, remoteLogo)
      .then((icon) => {
        if (!cancelled) {
          setLoaded({ source: remoteLogo, src: icon.dataUrl })
          setFailed(null)
        }
      })
      .catch(() => {
        if (!cancelled) setFailed(remoteLogo)
      })
    return () => {
      cancelled = true
    }
  }, [app.id, remoteLogo])

  useEffect(() => {
    if (!logoSrc) return

    const key = logo ?? logoSrc
    let cancelled = false
    const image = new Image()
    image.onload = () => {
      if (cancelled) return
      const trimmed = trimIconMargins(image)
      setProcessed(trimmed ? { source: key, src: trimmed } : null)
    }
    image.onerror = () => {
      if (!cancelled) setProcessed(null)
    }
    image.src = logoSrc

    return () => {
      cancelled = true
    }
  }, [logo, logoSrc])

  return (
    <div className="app-tile">
      <button
        type="button"
        className="app-tile-button"
        aria-label={`${app.name}, ${shortLabel ? `${state} (${shortLabel})` : state}${
          app.updateAvailable ? `, update available ${app.updateAvailable}` : ''
        }${app.inferred ? `, ${app.unverified ? 'unverified inferred recipe' : 'inferred recipe'}` : ''}. Open details.`}
        onClick={() => onOpen(app.id)}
      >
        <span
          className="app-tile-art"
          style={{
            background: logoSrc
              ? '#fff'
              : app.color || 'linear-gradient(135deg, #4b5563, #1f2937)',
          }}
        >
          {logoSrc && (
            <img
              className="app-tile-logo"
              src={logoSrc}
              alt=""
              aria-hidden="true"
              draggable={false}
              onError={() => setFailed(logo)}
            />
          )}
          {!logoSrc && <span className="app-tile-shade" aria-hidden="true" />}
          {activeProgress && (
            <span className="app-tile-progress" aria-hidden="true">
              <span className="app-tile-progress-label">
                {activeProgress.stage}
                {activeProgress.percent !== null
                  ? ` ${activeProgress.percent}%`
                  : ''}
              </span>
              <span className="app-tile-progress-track">
                <span
                  className="app-tile-progress-bar"
                  style={
                    activeProgress.percent !== null
                      ? { width: `${activeProgress.percent}%` }
                      : undefined
                  }
                />
              </span>
            </span>
          )}
          {app.state !== 'not_installed' && !installing && (
            <span
              className={`app-tile-status ${
                running ? 'app-tile-status--up' : 'app-tile-status--down'
              }`}
              aria-hidden="true"
            />
          )}
        </span>
        <span className="app-tile-name" title={app.name}>
          {app.name}
        </span>
        {app.inferred && (
          <span
            className={`app-tile-badge${
              app.unverified ? ' app-tile-badge--unverified' : ''
            }`}
          >
            {app.unverified ? 'Unverified' : 'Inferred'}
          </span>
        )}
      </button>
    </div>
  )
}