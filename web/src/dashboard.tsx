import { useCallback, useEffect, useMemo, useRef, useState } from 'preact/hooks'
import { DataBoundsDto, DeviceData, EnergySummaryDto, QuickChargeStatusDto } from '../../types/ts'
import { COMBINED_ID, DeviceSelect, combinedLabel, useCombinedInfo, useDeviceSelection, useDevices } from './device-select'
import { PageShell, PageTitle } from './layout'

// One polled reading, flattened for charting
type Sample = {
  t: number
  load: number | null
  pv: number | null
  soc: number | null
  vbat: number | null
  ibat: number | null
  gridV: number | null
  gridF: number | null
  temp: number | null
  custom: { [key: string]: number }
}

const LIVE_BUFFER = 720 // ~1h at 5s polls (drives live tiles + sparklines)
const HOUR_MS = 3_600_000
const DAY_MS = 86_400_000

type RangeId = '1h' | '6h' | '24h' | '7d' | '30d' | '90d' | '1y'

type RangePreset = {
  id: RangeId
  label: string
  liveTitle: string
  ms: number
  bucketSeconds?: number
}

const RANGE_PRESETS: RangePreset[] = [
  { id: '1h', label: '1h', liveTitle: 'last hour', ms: HOUR_MS },
  { id: '6h', label: '6h', liveTitle: 'last 6 hours', ms: 6 * HOUR_MS, bucketSeconds: 60 },
  { id: '24h', label: '24h', liveTitle: 'last 24 hours', ms: DAY_MS, bucketSeconds: 300 },
  { id: '7d', label: '7d', liveTitle: 'last 7 days', ms: 7 * DAY_MS, bucketSeconds: 1800 },
  { id: '30d', label: '30d', liveTitle: 'last 30 days', ms: 30 * DAY_MS, bucketSeconds: 3600 },
  { id: '90d', label: '90d', liveTitle: 'last 90 days', ms: 90 * DAY_MS, bucketSeconds: 14400 },
  { id: '1y', label: '1y', liveTitle: 'last year', ms: 365 * DAY_MS, bucketSeconds: 43200 },
]

const RANGE_STORAGE_KEY = 'dashboardRange'

function loadStoredRange(): RangeId {
  const saved = localStorage.getItem(RANGE_STORAGE_KEY)
  if (saved && RANGE_PRESETS.some(p => p.id === saved)) return saved as RangeId
  return '24h'
}

function toSample(d: DeviceData): Sample {
  const m = d.metrics
  return {
    t: Date.parse(d.timestamp),
    load: m.outputPowerWatts,
    pv: m.pvPowerWatts,
    soc: m.batterySocPercentage,
    vbat: m.batteryVoltage,
    ibat: m.batteryCurrent,
    gridV: m.gridVoltage,
    gridF: m.gridFrequency,
    temp: m.deviceTemperatureCelsius,
    custom: m.customMetrics || {},
  }
}

function dataEndpoint(deviceId: string): string {
  return deviceId === COMBINED_ID ? '/api/v1/combined/data' : `/api/v1/devices/${deviceId}/data`
}

function boundsEndpoint(deviceId: string): string {
  return deviceId === COMBINED_ID ? '/api/v1/combined/bounds' : `/api/v1/devices/${deviceId}/data/bounds`
}

function energyEndpoint(deviceId: string): string {
  return deviceId === COMBINED_ID ? '/api/v1/combined/energy' : `/api/v1/devices/${deviceId}/data/energy`
}

// Live WebSocket stream + 1h ring buffer for the top stat tiles & sparklines.
// Stays connected even while the user browses older chart history.
function useLiveStream(deviceId: string | null) {
  const [samples, setSamples] = useState<Sample[]>([])
  const [wsUp, setWsUp] = useState(false)
  const [error, setError] = useState<string | null>(null)

  useEffect(() => {
    setSamples([])
    setWsUp(false)
    setError(null)
    if (!deviceId) return

    let cancelled = false
    let ws: WebSocket | null = null
    let retry: ReturnType<typeof setTimeout> | null = null

    async function init() {
      try {
        const res = await fetch(`${dataEndpoint(deviceId!)}?limit=${LIVE_BUFFER}`)
        if (!res.ok) throw new Error(`${res.status} ${(await res.json().catch(() => null))?.details ?? res.statusText}`)
        const hist: DeviceData[] = await res.json()
        if (cancelled) return
        setSamples(hist.map(toSample).sort((a, b) => a.t - b.t))
        connect()
      } catch (e) {
        if (!cancelled) setError(String(e))
      }
    }

    function connect() {
      const proto = location.protocol === 'https:' ? 'wss' : 'ws'
      ws = new WebSocket(`${proto}://${location.host}/api/v1/ws`)
      ws.onopen = () => setWsUp(true)
      ws.onmessage = ev => {
        try {
          const env = JSON.parse(ev.data)
          const wanted = deviceId === COMBINED_ID ? 'combined_data' : 'device_data'
          if (env.messageType !== wanted || env.data?.deviceId !== deviceId) return
          const s = toSample(env.data as DeviceData)
          setSamples(prev => [...prev.filter(p => p.t !== s.t), s].slice(-LIVE_BUFFER))
        } catch { /* heartbeat or malformed frame */ }
      }
      ws.onclose = () => {
        setWsUp(false)
        if (!cancelled) retry = setTimeout(connect, 3000)
      }
    }

    init()
    return () => {
      cancelled = true
      if (retry) clearTimeout(retry)
      ws?.close()
    }
  }, [deviceId])

  return { samples, wsUp, error }
}

function useDataBounds(deviceId: string | null) {
  const [bounds, setBounds] = useState<DataBoundsDto | null>(null)

  useEffect(() => {
    setBounds(null)
    if (!deviceId) return
    let cancelled = false
    fetch(boundsEndpoint(deviceId))
      .then(r => (r.ok ? r.json() : null))
      .then((b: DataBoundsDto | null) => { if (!cancelled && b) setBounds(b) })
      .catch(() => {})
    return () => { cancelled = true }
  }, [deviceId])

  return bounds
}

// Fetches the selected time window (with server-side bucketing for >1h ranges)
// and appends live WebSocket updates when tailing `now` (`windowEnd === null`).
function useChartHistory(
  deviceId: string | null,
  preset: RangePreset,
  windowEnd: number | null,
  latestLive: Sample | null,
) {
  const [samples, setSamples] = useState<Sample[]>([])
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [domain, setDomain] = useState<[number, number]>(() => {
    const end = windowEnd ?? Date.now()
    return [end - preset.ms, end]
  })

  const prevDeviceRef = useRef<string | null>(deviceId)

  useEffect(() => {
    setError(null)
    if (prevDeviceRef.current !== deviceId) {
      prevDeviceRef.current = deviceId
      setSamples([])
    }
    if (!deviceId) {
      setSamples([])
      return
    }
    let cancelled = false
    const end = windowEnd ?? Date.now()
    const start = end - preset.ms
    setDomain([start, end])
    setLoading(true)

    const params = new URLSearchParams({
      start: new Date(start).toISOString(),
      end: new Date(end).toISOString(),
      limit: '1000',
    })
    if (preset.bucketSeconds) {
      params.set('bucketSeconds', String(preset.bucketSeconds))
    }

    fetch(`${dataEndpoint(deviceId)}?${params.toString()}`)
      .then(async res => {
        if (!res.ok) throw new Error(`${res.status} ${(await res.json().catch(() => null))?.details ?? res.statusText}`)
        return (await res.json()) as DeviceData[]
      })
      .then(hist => {
        if (cancelled) return
        setSamples(hist.map(toSample).sort((a, b) => a.t - b.t))
        setLoading(false)
      })
      .catch(e => {
        if (!cancelled) {
          setError(String(e))
          setLoading(false)
        }
      })

    return () => { cancelled = true }
  }, [deviceId, preset.id, windowEnd])

  // Stream incoming live readings into the chart when viewing Live mode.
  useEffect(() => {
    if (!deviceId || windowEnd !== null || !latestLive) return
    const end = Math.max(Date.now(), latestLive.t)
    const start = end - preset.ms
    setDomain([start, end])

    const bucketMs = (preset.bucketSeconds ?? 0) * 1000
    const incoming: Sample = bucketMs > 0
      ? { ...latestLive, t: Math.floor(latestLive.t / bucketMs) * bucketMs }
      : latestLive

    setSamples(prev => {
      const trimmed = prev.filter(p => p.t >= start - bucketMs)
      // For hourly/multi-hour averaged buckets, never overwrite an existing
      // server-averaged bucket with a single instantaneous WS reading.
      if ((preset.bucketSeconds ?? 0) >= 3600 && trimmed.some(p => p.t === incoming.t)) {
        return trimmed
      }
      const next = trimmed.filter(p => p.t !== incoming.t)
      next.push(incoming)
      next.sort((a, b) => a.t - b.t)
      return next.slice(-1000)
    })
  }, [deviceId, windowEnd, preset.id, preset.ms, preset.bucketSeconds, latestLive])

  return { samples, loading, error, domain }
}

// Fetches aggregated energy totals (kWh) for the selected chart window.
// Refreshes every 60s while tailing live (`windowEnd === null`).
function useEnergySummary(
  deviceId: string | null,
  preset: RangePreset,
  windowEnd: number | null,
  hasLive: boolean,
) {
  const [summary, setSummary] = useState<EnergySummaryDto | null>(null)
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const prevDeviceRef = useRef<string | null>(deviceId)
  const prevHasLiveRef = useRef(hasLive)
  const silentReloadRef = useRef<(() => void) | null>(null)

  useEffect(() => {
    setError(null)
    if (prevDeviceRef.current !== deviceId) {
      prevDeviceRef.current = deviceId
      setSummary(null)
    }
    if (!deviceId) {
      setSummary(null)
      setLoading(false)
      silentReloadRef.current = null
      return
    }

    let cancelled = false
    let activeAbort: AbortController | null = null

    async function load(silent: boolean) {
      activeAbort?.abort()
      const ac = new AbortController()
      activeAbort = ac
      if (!silent) setLoading(true)
      const end = windowEnd ?? Date.now()
      const start = end - preset.ms
      const params = new URLSearchParams({
        start: new Date(start).toISOString(),
        end: new Date(end).toISOString(),
      })
      try {
        const res = await fetch(`${energyEndpoint(deviceId!)}?${params.toString()}`, { signal: ac.signal })
        if (!res.ok) throw new Error(`${res.status} ${(await res.json().catch(() => null))?.details ?? res.statusText}`)
        const data: EnergySummaryDto = await res.json()
        if (cancelled || ac.signal.aborted) return
        setSummary(data)
        setError(null)
        setLoading(false)
      } catch (e: any) {
        if (cancelled || ac.signal.aborted || e?.name === 'AbortError') return
        setError(String(e))
        setLoading(false)
      }
    }

    silentReloadRef.current = () => { load(true) }
    load(false)
    if (windowEnd !== null) {
      return () => {
        cancelled = true
        activeAbort?.abort()
        silentReloadRef.current = null
      }
    }
    const timer = setInterval(() => { load(true) }, 60_000)
    return () => {
      cancelled = true
      activeAbort?.abort()
      silentReloadRef.current = null
      clearInterval(timer)
    }
  }, [deviceId, preset.id, preset.ms, windowEnd])

  // On a brand-new empty DB in live mode, refresh once when `hasLive` flips
  // false -> true rather than waiting for the 60s timer (and never on
  // `windowEnd` changes, where the main effect already triggered `load(false)`).
  useEffect(() => {
    const justBecameLive = !prevHasLiveRef.current && hasLive
    prevHasLiveRef.current = hasLive
    if (justBecameLive && windowEnd === null && summary != null && !summary.hasData) {
      silentReloadRef.current?.()
    }
  }, [hasLive, windowEnd, summary])

  return { summary, loading, error }
}

// Polls persisted quick-charge sessions and keeps a 1s UI countdown when active.
function useQuickCharge(targetIds: string[]) {
  const [sessions, setSessions] = useState<QuickChargeStatusDto[]>([])
  const [now, setNow] = useState(() => Date.now())
  const targetKey = targetIds.join(',')

  const refresh = useCallback(async () => {
    if (!targetIds.length) {
      setSessions([])
      return
    }
    try {
      const res = await fetch('/api/v1/quick-charge')
      if (!res.ok) return
      const all: QuickChargeStatusDto[] = await res.json()
      const set = new Set(targetIds)
      setSessions(all.filter(s => set.has(s.deviceId)))
    } catch { /* transient network error */ }
  }, [targetKey])

  useEffect(() => {
    refresh()
    if (!targetIds.length) return
    const poll = setInterval(refresh, 15_000)
    return () => clearInterval(poll)
  }, [refresh, targetKey])

  const active = sessions.some(s => s.active)
  const earliestEnd = useMemo(() => {
    const ends = sessions
      .map(s => (s.endsAt ? Date.parse(s.endsAt) : null))
      .filter((t): t is number => t != null)
    return ends.length ? Math.min(...ends) : null
  }, [sessions])

  useEffect(() => {
    if (!active) return
    setNow(Date.now())
    const tick = setInterval(() => setNow(Date.now()), 1000)
    return () => clearInterval(tick)
  }, [active])

  // Once the countdown crosses zero, poll briskly until backend restore completes.
  useEffect(() => {
    if (!active || earliestEnd == null || now < earliestEnd) return
    const fast = setInterval(refresh, 3000)
    return () => clearInterval(fast)
  }, [active, earliestEnd != null && now >= earliestEnd, refresh])

  return { sessions, active, now, refresh }
}

// --- formatting ---

const fmtW = (v: number | null) => (v == null ? '—' : v >= 10000 ? `${(v / 1000).toFixed(1)} kW` : `${Math.round(v)} W`)
const fmtV = (v: number | null) => (v == null ? '—' : `${v.toFixed(1)} V`)

function fmtAxisTick(t: number, spanMs: number): string {
  const d = new Date(t)
  if (spanMs <= 36 * HOUR_MS) {
    return d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })
  }
  if (spanMs <= 120 * DAY_MS) {
    return d.toLocaleDateString([], { month: 'short', day: 'numeric' })
  }
  return d.toLocaleDateString([], { month: 'short', year: '2-digit' })
}

function fmtTooltipTime(t: number, spanMs: number): string {
  const d = new Date(t)
  if (spanMs <= 12 * HOUR_MS) return d.toLocaleTimeString()
  if (spanMs <= 120 * DAY_MS) {
    return d.toLocaleString([], { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' })
  }
  return d.toLocaleString([], { year: 'numeric', month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' })
}

function fmtWindowLabel(preset: RangePreset, windowEnd: number | null, domain: [number, number]): string {
  if (windowEnd === null) return preset.liveTitle
  const [start, end] = domain
  const s = new Date(start)
  const e = new Date(end)
  if (preset.ms <= 6 * HOUR_MS) {
    const day = e.toLocaleDateString([], { month: 'short', day: 'numeric' })
    const t0 = s.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })
    const t1 = e.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })
    return `${day}, ${t0} – ${t1}`
  }
  if (preset.ms <= DAY_MS && s.toDateString() === e.toDateString()) {
    return e.toLocaleDateString([], { month: 'short', day: 'numeric', year: 'numeric' })
  }
  const opts: Intl.DateTimeFormatOptions = preset.ms >= 90 * DAY_MS
    ? { month: 'short', day: 'numeric', year: '2-digit' }
    : { month: 'short', day: 'numeric' }
  return `${s.toLocaleDateString([], opts)} – ${e.toLocaleDateString([], opts)}`
}

function toLocalDateInputValue(ms: number): string {
  const d = new Date(ms)
  const y = d.getFullYear()
  const m = String(d.getMonth() + 1).padStart(2, '0')
  const day = String(d.getDate()).padStart(2, '0')
  return `${y}-${m}-${day}`
}

function fmtCountdown(ms: number): string {
  const totalSec = Math.max(0, Math.ceil(ms / 1000))
  const h = Math.floor(totalSec / 3600)
  const m = Math.floor((totalSec % 3600) / 60)
  const s = totalSec % 60
  if (h > 0) return `${h}h ${String(m).padStart(2, '0')}m`
  if (m > 0) return `${m}m ${String(s).padStart(2, '0')}s`
  return `${s}s`
}

// --- charts ---

function useSize<T extends Element>() {
  const ref = useRef<T>(null)
  const [w, setW] = useState(0)
  useEffect(() => {
    if (!ref.current) return
    const ro = new ResizeObserver(es => setW(es[0].contentRect.width))
    ro.observe(ref.current)
    return () => ro.disconnect()
  }, [])
  return { ref, w }
}

type SeriesDef = { key: string; label: string; color: string; format: (v: number | null) => string }

// Multi-series line chart with area wash, gap handling, multi-tick time axis,
// crosshair + tooltip.
function LineChart(props: {
  points: { t: number; values: (number | null)[] }[]
  series: SeriesDef[]
  domain?: [number, number]
  gapThresholdMs?: number
  yMax?: number
  height?: number
  yTicks?: number
  emptyText?: string
  loading?: boolean
}) {
  const { points, series } = props
  const h = props.height ?? 140
  const { ref, w } = useSize<HTMLDivElement>()
  const [hover, setHover] = useState<number | null>(null)

  const pad = { l: 40, r: 12, t: 8, b: 18 }
  const iw = Math.max(0, w - pad.l - pad.r)
  const ih = h - pad.t - pad.b

  const flat = points.flatMap(p => p.values).filter((v): v is number => v != null)
  const dataLo = flat.length ? Math.min(...flat) : 0
  let lo = dataLo
  let hi = flat.length ? Math.max(...flat) : 1
  if (hi - lo < 1e-9) { lo -= 1; hi += 1 }
  const span = hi - lo
  lo -= span * 0.08
  hi += span * 0.08
  if (lo < 0 && dataLo >= 0) lo = 0
  if (props.yMax != null && hi > props.yMax) hi = props.yMax

  const dataT0 = points.length ? points[0].t : 0
  const dataT1 = points.length ? points[points.length - 1].t : 1
  const t0 = props.domain ? Math.min(props.domain[0], dataT0 || props.domain[0]) : dataT0
  const t1 = props.domain ? Math.max(props.domain[1], dataT1 || props.domain[1]) : dataT1
  const timeSpan = Math.max(1, t1 - t0)

  const x = (t: number) => pad.l + ((t - t0) / timeSpan) * iw
  const y = (v: number) => pad.t + ih - ((v - lo) / (hi - lo)) * ih

  // Clean Y tick values: 1/2/5 × 10^n steps within the domain
  const { ticks, tickStep } = useMemo(() => {
    const n = props.yTicks ?? 3
    const raw = (hi - lo) / n
    const mag = Math.pow(10, Math.floor(Math.log10(raw)))
    const step = [1, 2, 5, 10].map(m => m * mag).find(s => s >= raw) || raw
    const out: number[] = []
    for (let v = Math.ceil(lo / step) * step; v <= hi + 1e-9; v += step) out.push(v)
    return { ticks: out, tickStep: step }
  }, [lo, hi, props.yTicks])

  // Evenly distributed X axis ticks sized to avoid overlapping labels
  const xTicks = useMemo(() => {
    const count = Math.max(2, Math.min(6, Math.floor(iw / 110) + 1))
    const out: number[] = []
    for (let i = 0; i < count; i++) {
      out.push(t0 + (timeSpan * i) / (count - 1))
    }
    return out
  }, [t0, timeSpan, iw])

  function onMove(e: PointerEvent) {
    if (!points.length || !ref.current) return
    const px = e.clientX - ref.current.getBoundingClientRect().left
    let best = 0
    let bestD = Infinity
    points.forEach((p, i) => {
      const d = Math.abs(x(p.t) - px)
      if (d < bestD) { bestD = d; best = i }
    })
    setHover(best)
  }

  const hp = hover != null && hover < points.length ? points[hover] : null
  const tickFmt = (v: number) => {
    if (Math.abs(hi) >= 10000) return `${(v / 1000).toFixed(1)}k`
    const decimals = tickStep >= 1 ? 0 : tickStep >= 0.1 ? 1 : 2
    return v.toLocaleString(undefined, { minimumFractionDigits: decimals, maximumFractionDigits: decimals })
  }

  const gapMs = props.gapThresholdMs ?? Math.max(timeSpan / 20, 5 * 60_000)
  const tooltipLeft = hp
    ? (x(hp.t) > w - 165 ? Math.max(0, x(hp.t) - 155) : Math.min(x(hp.t) + 10, Math.max(w - 155, 0)))
    : 0

  return (
    <div ref={ref} class="relative" style={{ height: `${h}px` }} onPointerMove={onMove as any} onPointerLeave={() => setHover(null)}>
      {w > 0 && points.length > 0 && (
        <svg width={w} height={h} class="block" style={{ opacity: props.loading ? 0.55 : 1, transition: 'opacity 120ms' }}>
          {ticks.map(tv => (
            <g>
              <line x1={pad.l} x2={w - pad.r} y1={y(tv)} y2={y(tv)} stroke="var(--vz-grid)" stroke-width="1" />
              <text x={pad.l - 6} y={y(tv) + 3} text-anchor="end" font-size="10" fill="var(--vz-ink-3)">{tickFmt(tv)}</text>
            </g>
          ))}
          {xTicks.map((tv, i) => (
            <text
              x={x(tv)}
              y={h - 4}
              text-anchor={i === 0 ? 'start' : i === xTicks.length - 1 ? 'end' : 'middle'}
              font-size="10"
              fill="var(--vz-ink-3)"
            >
              {fmtAxisTick(tv, timeSpan)}
            </text>
          ))}
          {series.map((s, si) => {
            // Split into contiguous segments whenever values are missing or there's a large time gap.
            const segments: { t: number; v: number }[][] = []
            let cur: { t: number; v: number }[] = []
            for (const p of points) {
              const v = p.values[si]
              if (v == null) {
                if (cur.length) { segments.push(cur); cur = [] }
                continue
              }
              if (cur.length) {
                const prevPt = cur[cur.length - 1]
                const dt = p.t - prevPt.t
                // Hourly-downsampled history (>retention window) has points 1h apart
                // on exact UTC hour boundaries; keep consecutive hourly points linked
                // even when viewing 6h/24h presets, while still breaking real gaps.
                const isConsecutiveHourly =
                  prevPt.t % HOUR_MS === 0 && p.t % HOUR_MS === 0 && dt <= 90 * 60_000
                if (dt > gapMs && !isConsecutiveHourly) {
                  segments.push(cur)
                  cur = []
                }
              }
              cur.push({ t: p.t, v })
            }
            if (cur.length) segments.push(cur)
            const lastSeg = segments[segments.length - 1]
            const lastPt = lastSeg?.[lastSeg.length - 1]

            return (
              <g>
                {segments.map(seg => {
                  if (seg.length === 1) {
                    return <circle cx={x(seg[0].t)} cy={y(seg[0].v)} r="3" fill={s.color} />
                  }
                  const path = seg.map(pt => `${x(pt.t)},${y(pt.v)}`).join(' ')
                  return (
                    <>
                      <polygon
                        points={`${x(seg[0].t)},${pad.t + ih} ${path} ${x(seg[seg.length - 1].t)},${pad.t + ih}`}
                        fill={s.color}
                        opacity="0.1"
                      />
                      <polyline points={path} fill="none" stroke={s.color} stroke-width="2" stroke-linejoin="round" stroke-linecap="round" />
                    </>
                  )
                })}
                {lastPt && (
                  <circle cx={x(lastPt.t)} cy={y(lastPt.v)} r="4" fill={s.color} stroke="var(--vz-surface)" stroke-width="2" />
                )}
              </g>
            )
          })}
          {hp && <line x1={x(hp.t)} x2={x(hp.t)} y1={pad.t} y2={pad.t + ih} stroke="var(--vz-baseline)" stroke-width="1" />}
          {hp && series.map((s, si) => hp.values[si] != null && (
            <circle cx={x(hp.t)} cy={y(hp.values[si]!)} r="4" fill={s.color} stroke="var(--vz-surface)" stroke-width="2" />
          ))}
        </svg>
      )}
      {hp && (
        <div
          class="absolute z-10 rounded px-2.5 py-1.5 text-xs shadow-md pointer-events-none"
          style={{
            left: `${tooltipLeft}px`,
            top: '4px',
            background: 'var(--vz-surface)',
            border: '1px solid var(--vz-border)',
            color: 'var(--vz-ink)',
          }}
        >
          <div style={{ color: 'var(--vz-ink-3)' }}>{fmtTooltipTime(hp.t, timeSpan)}</div>
          {series.map((s, si) => (
            <div class="flex items-center gap-1.5 whitespace-nowrap">
              <span style={{ background: s.color, width: '10px', height: '2px', display: 'inline-block' }} />
              <span class="font-semibold">{s.format(hp.values[si])}</span>
              <span style={{ color: 'var(--vz-ink-2)' }}>{s.label}</span>
            </div>
          ))}
        </div>
      )}
      {points.length === 0 && (
        <div class="h-full flex items-center justify-center text-sm" style={{ color: 'var(--vz-ink-3)' }}>
          {props.loading ? 'Loading history…' : (props.emptyText ?? 'Collecting data…')}
        </div>
      )}
    </div>
  )
}

function Sparkline({ points, color }: { points: { t: number; v: number | null }[]; color: string }) {
  const { ref, w } = useSize<HTMLDivElement>()
  const h = 36
  const vals = points.map(p => p.v).filter((v): v is number => v != null)
  let lo = vals.length ? Math.min(...vals) : 0
  let hi = vals.length ? Math.max(...vals) : 1
  if (hi - lo < 1e-9) hi += 1 // flat series sits at the bottom, not mid-air
  const t0 = points.length ? points[0].t : 0
  const t1 = points.length ? points[points.length - 1].t : 1
  const x = (t: number) => (t1 === t0 ? w : ((t - t0) / (t1 - t0)) * (w - 6))
  const y = (v: number) => 3 + (h - 6) - ((v - lo) / (hi - lo)) * (h - 6)
  const path = points.filter(p => p.v != null).map(p => `${x(p.t)},${y(p.v!)}`).join(' ')
  const last = [...points].reverse().find(p => p.v != null)
  return (
    <div ref={ref} style={{ height: `${h}px` }}>
      {w > 0 && points.length > 1 && (
        <svg width={w} height={h} class="block">
          <polygon points={`0,${h} ${path} ${x(t1)},${h}`} fill={color} opacity="0.1" />
          <polyline points={path} fill="none" stroke={color} stroke-width="2" stroke-linejoin="round" stroke-linecap="round" />
          {last && last.v != null && (
            <circle cx={x(last.t)} cy={y(last.v)} r="4" fill={color} stroke="var(--vz-surface)" stroke-width="2" />
          )}
        </svg>
      )}
    </div>
  )
}

// --- tiles & cards ---

function Card(props: { title?: string; children: any; class?: string }) {
  return (
    <div
      class={'rounded-lg p-4 ' + (props.class || '')}
      style={{ background: 'var(--vz-surface)', border: '1px solid var(--vz-border)' }}
    >
      {props.title && (
        <div class="text-sm font-medium mb-2" style={{ color: 'var(--vz-ink-2)' }}>{props.title}</div>
      )}
      {props.children}
    </div>
  )
}

function StatTile(props: {
  label: string
  value: string
  sub?: string
  color: string
  spark?: { t: number; v: number | null }[]
}) {
  return (
    <Card>
      <div class="flex items-center gap-2 text-sm" style={{ color: 'var(--vz-ink-2)' }}>
        <span class="inline-block rounded-full" style={{ width: '8px', height: '8px', background: props.color }} />
        {props.label}
      </div>
      <div class="text-3xl font-semibold mt-1" style={{ color: 'var(--vz-ink)' }}>{props.value}</div>
      {props.sub && <div class="text-sm mt-0.5" style={{ color: 'var(--vz-ink-3)' }}>{props.sub}</div>}
      {props.spark && <div class="mt-2"><Sparkline points={props.spark} color={props.color} /></div>}
    </Card>
  )
}

function SocMeter({ soc }: { soc: number }) {
  return (
    <div class="rounded-full overflow-hidden mt-2" style={{ height: '8px', background: 'var(--vz-batt-track)' }}>
      <div class="h-full rounded-full" style={{ width: `${Math.min(100, Math.max(0, soc))}%`, background: 'var(--vz-batt)' }} />
    </div>
  )
}

const QC_DURATIONS = [
  { minutes: 30, label: '30 min' },
  { minutes: 60, label: '1 hour' },
  { minutes: 120, label: '2 hours' },
  { minutes: 180, label: '3 hours' },
]

function QuickChargeModal({ targetCount, busy, error, onStart, onClose }: {
  targetCount: number
  busy: boolean
  error: string | null
  onStart: (minutes: number) => void
  onClose: () => void
}) {
  const [minutes, setMinutes] = useState(60)
  return (
    <div class="fixed inset-0 z-30 flex items-center justify-center p-4" style={{ background: 'rgba(0,0,0,0.4)' }}>
      <div class="vz-card w-[440px] max-w-full">
        <div class="px-4 py-3 font-semibold" style={{ borderBottom: '1px solid var(--vz-border)', color: 'var(--vz-ink)' }}>
          Start Quick Charge{targetCount > 1 ? ` (${targetCount} inverters)` : ''}
        </div>
        <div class="p-4 space-y-3 text-sm">
          <p style={{ color: 'var(--vz-ink-2)' }}>
            Temporarily enables AC battery charging from your grid/AC input using your configured
            charge current limit. Your previous AC charge settings are saved and automatically
            restored when the timer finishes or when you stop early.
          </p>
          <div>
            <div class="mb-1.5 text-xs font-medium" style={{ color: 'var(--vz-ink-2)' }}>Duration</div>
            <div class="grid grid-cols-4 gap-2">
              {QC_DURATIONS.map(d => {
                const selected = minutes === d.minutes
                return (
                  <button
                    type="button"
                    class="vz-btn text-center"
                    style={selected
                      ? { background: 'var(--vz-batt)', color: '#fff', fontWeight: 500 }
                      : { color: 'var(--vz-ink-2)', border: '1px solid var(--vz-border)' }}
                    onClick={() => setMinutes(d.minutes)}
                  >
                    {d.label}
                  </button>
                )
              })}
            </div>
          </div>
          {error && <div class="text-xs" style={{ color: 'var(--vz-crit)' }}>{error}</div>}
        </div>
        <div class="px-4 py-3 flex justify-end gap-2" style={{ borderTop: '1px solid var(--vz-border)' }}>
          <button class="vz-btn vz-btn-ghost" disabled={busy} onClick={onClose}>Cancel</button>
          <button
            class="vz-btn"
            style={{ background: 'var(--vz-batt)', color: '#fff', opacity: busy ? 0.6 : 1 }}
            disabled={busy}
            onClick={() => onStart(minutes)}
          >
            {busy ? 'Starting…' : 'Start Quick Charge'}
          </button>
        </div>
      </div>
    </div>
  )
}

function ChartHistoryBar({
  preset,
  windowEnd,
  domain,
  bounds,
  onSelectPreset,
  onStep,
  onPickDate,
  onGoLive,
}: {
  preset: RangePreset
  windowEnd: number | null
  domain: [number, number]
  bounds: DataBoundsDto | null
  onSelectPreset: (id: RangeId) => void
  onStep: (dir: -1 | 1) => void
  onPickDate: (ymd: string) => void
  onGoLive: () => void
}) {
  const earliestMs = bounds?.earliest ? Date.parse(bounds.earliest) : null
  const canStepBack = earliestMs == null || domain[0] > earliestMs
  const isLive = windowEnd === null
  const dateVal = toLocalDateInputValue(windowEnd ?? Date.now())
  const minDate = earliestMs != null ? toLocalDateInputValue(earliestMs) : undefined
  const maxDate = toLocalDateInputValue(Date.now())

  return (
    <div
      class="rounded-lg px-3 py-2 flex items-center justify-between flex-wrap gap-2"
      style={{ background: 'var(--vz-surface)', border: '1px solid var(--vz-border)' }}
    >
      <div class="flex items-center gap-1 flex-wrap" role="group" aria-label="Chart time range">
        {RANGE_PRESETS.map(p => {
          const active = p.id === preset.id
          return (
            <button
              type="button"
              class="text-xs px-2.5 py-1 rounded-md transition-colors"
              style={active
                ? { background: 'var(--vz-load)', color: '#fff', fontWeight: 500 }
                : { color: 'var(--vz-ink-2)', background: 'transparent' }}
              onClick={() => onSelectPreset(p.id)}
            >
              {p.label}
            </button>
          )
        })}
      </div>

      <div class="flex items-center gap-1.5 flex-wrap text-xs">
        <button
          type="button"
          class="vz-btn vz-btn-ghost px-2 py-1 text-xs"
          style={{ opacity: canStepBack ? 1 : 0.4 }}
          disabled={!canStepBack}
          title="Previous period"
          aria-label="Previous period"
          onClick={() => onStep(-1)}
        >
          ‹
        </button>
        <input
          type="date"
          class="vz-input text-xs py-1 px-2"
          style={{ width: 'auto' }}
          aria-label="Jump to date"
          value={dateVal}
          min={minDate}
          max={maxDate}
          onChange={(e: any) => {
            if (e.target.value) onPickDate(e.target.value)
          }}
        />
        <button
          type="button"
          class="vz-btn vz-btn-ghost px-2 py-1 text-xs"
          style={{ opacity: isLive ? 0.4 : 1 }}
          disabled={isLive}
          title="Next period"
          aria-label="Next period"
          onClick={() => onStep(1)}
        >
          ›
        </button>
        {!isLive && (
          <button
            type="button"
            class="vz-btn vz-btn-primary px-2.5 py-1 text-xs"
            onClick={onGoLive}
          >
            Live
          </button>
        )}
        {earliestMs != null && (
          <span class="hidden sm:inline pl-1" style={{ color: 'var(--vz-ink-3)' }}>
            since {new Date(earliestMs).toLocaleDateString([], { month: 'short', day: 'numeric', year: 'numeric' })}
          </span>
        )}
      </div>
    </div>
  )
}

function EnergyBars({ rows, loading }: { rows: { label: string; kwh: number }[]; loading?: boolean }) {
  const max = Math.max(0.1, ...rows.map(r => r.kwh))
  const fmtKwh = (v: number) => v.toLocaleString(undefined, { minimumFractionDigits: 1, maximumFractionDigits: 1 })
  return (
    <div class="space-y-2" style={{ opacity: loading ? 0.55 : 1, transition: 'opacity 120ms' }}>
      {rows.map(r => (
        <div class="flex items-center gap-2 text-sm">
          <div class="w-24 shrink-0" style={{ color: 'var(--vz-ink-2)' }}>{r.label}</div>
          <div class="flex-1 flex items-center gap-2">
            <div
              class="h-4"
              style={{
                width: `${(r.kwh / max) * 100}%`,
                minWidth: r.kwh > 0 ? '3px' : '0',
                background: 'var(--vz-seq)',
                borderRadius: '0 4px 4px 0',
              }}
            />
            <span class="tabular-nums whitespace-nowrap" style={{ color: 'var(--vz-ink)' }}>{fmtKwh(r.kwh)} kWh</span>
          </div>
        </div>
      ))}
    </div>
  )
}

function FlowStrip({ s }: { s: Sample }) {
  const pvW = s.pv ?? 0
  const imp = s.custom['import_power'] ?? 0
  const exp = s.custom['export_power'] ?? 0
  // Prefer the inverter's direct watt readings. Older persisted samples and
  // protocols without them fall back to battery voltage × signed current.
  const chargeW = s.custom['battery_charge_power']
  const dischargeW = s.custom['battery_discharge_power']
  const battW = chargeW != null && dischargeW != null
    ? chargeW - dischargeW
    : s.vbat != null && s.ibat != null ? s.vbat * s.ibat : null
  const node = (color: string, name: string, detail: string) => (
    <div class="flex items-center gap-2">
      <span class="inline-block rounded-full" style={{ width: '10px', height: '10px', background: color }} />
      <div>
        <div class="text-sm" style={{ color: 'var(--vz-ink-2)' }}>{name}</div>
        <div class="font-semibold" style={{ color: 'var(--vz-ink)' }}>{detail}</div>
      </div>
    </div>
  )
  return (
    <div class="flex flex-wrap items-center gap-x-8 gap-y-3">
      {node('var(--vz-pv)', 'Solar', fmtW(pvW))}
      <span style={{ color: 'var(--vz-ink-3)' }}>→</span>
      {node('var(--vz-load)', 'Load', fmtW(s.load))}
      <span style={{ color: 'var(--vz-ink-3)' }}>←</span>
      {node('var(--vz-grid-s)', 'Grid', exp > imp ? `exporting ${fmtW(exp)}` : imp > 0 ? `importing ${fmtW(imp)}` : 'idle')}
      <span style={{ color: 'var(--vz-ink-3)' }}>·</span>
      {node(
        'var(--vz-batt)',
        'Battery',
        battW == null ? '—' : Math.abs(battW) < 15 ? 'idle' : battW > 0 ? `charging ${fmtW(battW)}` : `discharging ${fmtW(-battW)}`,
      )}
      {s.custom['ac_input_is_generator'] === 1 && (
        <>
          <span style={{ color: 'var(--vz-ink-3)' }}>·</span>
          {node('var(--vz-gen)', 'Generator', (s.custom['gen_power'] ?? 0) > 0 ? fmtW(s.custom['gen_power']) : 'off')}
        </>
      )}
    </div>
  )
}

// --- page ---

export function DashboardPage() {
  const { devices, error: devicesError } = useDevices()
  const combinedInfo = useCombinedInfo()
  const { device, combined: combinedSelected, select } = useDeviceSelection('dashboardSelection', devices, !!combinedInfo?.available)
  // Hold off until we know whether the combined view is available, so the
  // combined default doesn't first load a single device.
  const selectedId = combinedInfo === undefined ? null : combinedSelected ? COMBINED_ID : device?.id ?? null

  const [presetId, setPresetId] = useState<RangeId>(loadStoredRange)
  const [windowEnd, setWindowEnd] = useState<number | null>(null)
  const preset = useMemo(() => RANGE_PRESETS.find(p => p.id === presetId) ?? RANGE_PRESETS[2], [presetId])

  const { samples: liveSamples, wsUp, error: liveError } = useLiveStream(selectedId)
  const latest = liveSamples.length ? liveSamples[liveSamples.length - 1] : null
  const bounds = useDataBounds(selectedId)
  const { samples: chartSamples, loading: chartLoading, error: chartError, domain } = useChartHistory(
    selectedId,
    preset,
    windowEnd,
    latest,
  )
  const { summary: energySummary, loading: energyLoading, error: energyError } = useEnergySummary(
    selectedId,
    preset,
    windowEnd,
    latest != null,
  )

  // Quick Charge targets: the selected single inverter, or all configurable
  // members when viewing the combined parallel system.
  const qcTargetIds = useMemo(() => {
    if (!devices || !selectedId) return []
    if (selectedId === COMBINED_ID) {
      const members = new Set(combinedInfo?.memberIds ?? [])
      return devices.filter(d => members.has(d.id) && d.supportsSettings).map(d => d.id)
    }
    return device?.supportsSettings ? [device.id] : []
  }, [devices, selectedId, combinedInfo, device])

  const qc = useQuickCharge(qcTargetIds)
  const [qcModalOpen, setQcModalOpen] = useState(false)
  const [qcBusy, setQcBusy] = useState(false)
  const [qcError, setQcError] = useState<string | null>(null)

  const error = devicesError || liveError || chartError || energyError
  const stale = latest ? Date.now() - latest.t > 30_000 : true

  const selectPreset = (id: RangeId) => {
    localStorage.setItem(RANGE_STORAGE_KEY, id)
    setPresetId(id)
  }

  const stepWindow = (dir: -1 | 1) => {
    const base = windowEnd ?? Date.now()
    const next = base + dir * preset.ms
    if (next >= Date.now()) {
      setWindowEnd(null)
    } else {
      setWindowEnd(next)
    }
  }

  const pickDate = (ymd: string) => {
    const [y, m, d] = ymd.split('-').map(Number)
    if (!y || !m || !d) return
    const endOfDay = new Date(y, m - 1, d, 23, 59, 59, 999).getTime()
    if (endOfDay >= Date.now()) {
      setWindowEnd(null)
    } else {
      setWindowEnd(endOfDay)
    }
  }

  async function startQuickCharge(durationMinutes: number) {
    setQcBusy(true)
    setQcError(null)
    const alreadyActive = new Set(qc.sessions.filter(s => s.active).map(s => s.deviceId))
    const toStart = qcTargetIds.filter(id => !alreadyActive.has(id))
    const failures: string[] = []
    for (const id of toStart) {
      try {
        const res = await fetch(`/api/v1/devices/${id}/quick-charge`, {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ durationMinutes }),
        })
        if (!res.ok) {
          let msg = res.statusText
          try { msg = (await res.json()).details || msg } catch { /* not json */ }
          failures.push(msg)
        }
      } catch (e: any) {
        failures.push(e?.message || String(e))
      }
    }
    await qc.refresh()
    if (failures.length) {
      setQcError(failures.join('; '))
    } else {
      setQcModalOpen(false)
    }
    setQcBusy(false)
  }

  async function stopQuickCharge() {
    setQcBusy(true)
    setQcError(null)
    const activeIds = qc.sessions.map(s => s.deviceId)
    const failures: string[] = []
    for (const id of activeIds) {
      try {
        const res = await fetch(`/api/v1/devices/${id}/quick-charge`, { method: 'DELETE' })
        if (!res.ok) {
          let msg = res.statusText
          try { msg = (await res.json()).details || msg } catch { /* not json */ }
          failures.push(msg)
        }
      } catch (e: any) {
        failures.push(e?.message || String(e))
      }
    }
    await qc.refresh()
    if (failures.length) {
      setQcError(failures.join('; '))
    }
    setQcBusy(false)
  }

  const spark = (pick: (s: Sample) => number | null) => liveSamples.map(s => ({ t: s.t, v: pick(s) }))
  const powerPoints = useMemo(
    () => chartSamples.map(s => ({ t: s.t, values: [s.load, s.pv] })),
    [chartSamples],
  )
  const socPoints = useMemo(
    () => chartSamples.map(s => ({ t: s.t, values: [s.soc] })),
    [chartSamples],
  )

  const gapThresholdMs = Math.max((preset.bucketSeconds ?? 60) * 3000, 5 * 60_000)
  const windowLabel = fmtWindowLabel(preset, windowEnd, domain)
  const emptyChartText = windowEnd === null ? 'Collecting data…' : 'No data recorded in this period'

  const c = latest?.custom || {}
  const solarDay = (c['pv1_day_kwh'] ?? 0) + (c['pv2_day_kwh'] ?? 0) + (c['pv3_day_kwh'] ?? 0)
  const energyRows = energySummary?.hasData
    ? [
        { label: 'Solar', kwh: energySummary.solarKwh },
        { label: 'Load', kwh: energySummary.loadKwh },
        { label: 'Charged', kwh: energySummary.chargedKwh },
        { label: 'Discharged', kwh: energySummary.dischargedKwh },
        { label: 'Imported', kwh: energySummary.importedKwh },
        { label: 'Exported', kwh: energySummary.exportedKwh },
        ...(energySummary.generatorKwh != null ? [{ label: 'Generator', kwh: energySummary.generatorKwh }] : []),
      ]
    : []

  const powerSeries: SeriesDef[] = [
    { key: 'load', label: 'Load', color: 'var(--vz-load)', format: fmtW },
    { key: 'pv', label: 'Solar', color: 'var(--vz-pv)', format: fmtW },
  ]
  const socSeries: SeriesDef[] = [
    { key: 'soc', label: 'SOC', color: 'var(--vz-batt)', format: v => (v == null ? '—' : `${Math.round(v)}%`) },
  ]

  const qcActiveCharging = qc.sessions.some(s => s.active && !s.restoring)
  const qcRestoring = qc.sessions.some(s => s.restoring)
  const qcAllRestoring = qc.active && !qcActiveCharging && qcRestoring
  const qcLastError = qc.sessions.find(s => s.lastError)?.lastError ?? qcError
  const qcRemainingMs = useMemo(() => {
    const ends = qc.sessions
      .map(s => (s.endsAt ? Date.parse(s.endsAt) : null))
      .filter((t): t is number => t != null)
    if (!ends.length) return 0
    return Math.max(0, Math.max(...ends) - qc.now)
  }, [qc.sessions, qc.now])

  return (
    <PageShell
      header={
        <>
          <PageTitle>Dashboard</PageTitle>
          <DeviceSelect
            devices={combinedInfo === undefined ? [] : devices || []}
            selected={selectedId}
            onSelect={id => { select(id); setWindowEnd(null) }}
            combinedLabel={combinedInfo?.available ? combinedLabel(combinedInfo) : undefined}
          />
          <span
            class="inline-flex items-center gap-1.5 text-xs px-2 py-0.5 rounded-full"
            style={{
              color: !stale && wsUp ? 'var(--vz-good-text)' : 'var(--vz-crit)',
              background: 'var(--vz-surface)',
              border: '1px solid var(--vz-border)',
            }}
          >
            <span class="inline-block rounded-full" style={{ width: '7px', height: '7px', background: !stale && wsUp ? 'var(--vz-good)' : 'var(--vz-crit)' }} />
            {!stale && wsUp ? 'Live' : wsUp ? 'Stale data' : 'Disconnected'}
          </span>
          {latest && <span class="text-xs" style={{ color: 'var(--vz-ink-3)' }}>updated {new Date(latest.t).toLocaleTimeString()}</span>}
        </>
      }
    >
      {error && <Card><div style={{ color: 'var(--vz-crit)' }}>Error: {error}</div></Card>}
      {!error && devices != null && !selectedId && combinedInfo !== undefined && <Card><div style={{ color: 'var(--vz-ink-2)' }}>No devices configured yet — add one on the Devices page.</div></Card>}

      {selectedId && (
        <>
          <div class="grid gap-3 grid-cols-1 sm:grid-cols-2 lg:grid-cols-4">
            <StatTile
              label="Load"
              value={fmtW(latest?.load ?? null)}
              sub={latest ? `today ${(c['load_day_kwh'] ?? 0).toFixed(1)} kWh` : undefined}
              color="var(--vz-load)"
              spark={spark(s => s.load)}
            />
            <StatTile
              label="Solar"
              value={fmtW(latest?.pv ?? null)}
              sub={latest ? `today ${solarDay.toFixed(1)} kWh` : undefined}
              color="var(--vz-pv)"
              spark={spark(s => s.pv)}
            />
            <Card>
              <div class="flex items-center gap-2 text-sm" style={{ color: 'var(--vz-ink-2)' }}>
                <span class="inline-block rounded-full" style={{ width: '8px', height: '8px', background: 'var(--vz-batt)' }} />
                Battery
              </div>
              <div class="text-3xl font-semibold mt-1" style={{ color: 'var(--vz-ink)' }}>
                {latest?.soc != null ? `${Math.round(latest.soc)}%` : '—'}
              </div>
              <div class="text-sm mt-0.5" style={{ color: 'var(--vz-ink-3)' }}>
                {fmtV(latest?.vbat ?? null)}{latest?.ibat != null ? ` · ${latest.ibat.toFixed(1)} A` : ''}
              </div>
              {latest?.soc != null && <SocMeter soc={latest.soc} />}
              {qcTargetIds.length > 0 && (
                <div class="mt-2.5">
                  {qc.active ? (
                    <div class="flex items-center justify-between gap-2">
                      <span class="inline-flex items-center gap-1.5 text-xs font-medium min-w-0 truncate" style={{ color: qcAllRestoring ? 'var(--vz-pv)' : 'var(--vz-good-text)' }}>
                        <span
                          class="inline-block rounded-full shrink-0"
                          style={{ width: '7px', height: '7px', background: qcAllRestoring ? 'var(--vz-pv)' : 'var(--vz-good)' }}
                        />
                        {qcAllRestoring
                          ? 'Restoring settings…'
                          : `Quick Charge · ${fmtCountdown(qcRemainingMs)}${qcRestoring ? ' (1 restoring)' : ''}`}
                      </span>
                      <button
                        type="button"
                        class="vz-btn vz-btn-danger px-2 py-0.5 text-xs shrink-0"
                        disabled={qcBusy}
                        onClick={stopQuickCharge}
                      >
                        {qcBusy ? 'Stopping…' : qcAllRestoring ? 'Retry' : 'Stop'}
                      </button>
                    </div>
                  ) : (
                    <button
                      type="button"
                      class="vz-btn vz-btn-ghost w-full py-1 text-xs font-medium flex items-center justify-center gap-1.5"
                      style={{ color: 'var(--vz-batt)' }}
                      onClick={() => { setQcError(null); setQcModalOpen(true) }}
                    >
                      <svg width="12" height="12" viewBox="0 0 16 16" fill="currentColor" aria-hidden="true">
                        <path d="M9.5 1L3 9h4.5L6.5 15 13 7H8.5L9.5 1z" />
                      </svg>
                      Quick Charge
                    </button>
                  )}
                  {qcLastError && !qcModalOpen && (
                    <div class="text-xs mt-1 truncate" style={{ color: 'var(--vz-crit)' }} title={qcLastError}>
                      {qcLastError}
                    </div>
                  )}
                </div>
              )}
            </Card>
            <StatTile
              label="Grid"
              value={fmtV(latest?.gridV ?? null)}
              sub={latest?.gridF != null ? `${latest.gridF.toFixed(2)} Hz` : undefined}
              color="var(--vz-grid-s)"
              spark={spark(s => s.gridV)}
            />
          </div>

          <ChartHistoryBar
            preset={preset}
            windowEnd={windowEnd}
            domain={domain}
            bounds={bounds}
            onSelectPreset={selectPreset}
            onStep={stepWindow}
            onPickDate={pickDate}
            onGoLive={() => setWindowEnd(null)}
          />

          <Card title={`Power — ${windowLabel}`}>
            <div class="flex items-center gap-4 text-xs mb-1" style={{ color: 'var(--vz-ink-2)' }}>
              {powerSeries.map(s => (
                <span class="inline-flex items-center gap-1.5">
                  <span style={{ background: s.color, width: '12px', height: '2px', display: 'inline-block' }} />
                  {s.label}
                </span>
              ))}
            </div>
            <LineChart
              points={powerPoints}
              series={powerSeries}
              domain={domain}
              gapThresholdMs={gapThresholdMs}
              height={180}
              emptyText={emptyChartText}
              loading={chartLoading}
            />
          </Card>

          <div class="grid gap-3 grid-cols-1 lg:grid-cols-2">
            <Card title={`Battery SOC — ${windowLabel}`}>
              <LineChart
                points={socPoints}
                series={socSeries}
                domain={domain}
                gapThresholdMs={gapThresholdMs}
                yMax={100}
                height={140}
                emptyText={emptyChartText}
                loading={chartLoading}
              />
            </Card>
            <Card title={`Energy — ${windowLabel}`}>
              {energyRows.length ? (
                <EnergyBars rows={energyRows} loading={energyLoading} />
              ) : (
                <div class="text-sm" style={{ color: 'var(--vz-ink-3)' }}>
                  {energyLoading ? 'Loading history…' : emptyChartText}
                </div>
              )}
            </Card>
          </div>

          <div class="grid gap-3 grid-cols-1 lg:grid-cols-2">
            <Card title="Power flow">
              {latest ? <FlowStrip s={latest} /> : <div style={{ color: 'var(--vz-ink-3)' }}>Waiting for data…</div>}
            </Card>
            {c['ac_input_is_generator'] === 1 && <Card title="Generator">
              {latest ? (
                <div class="flex flex-wrap gap-x-8 gap-y-2 text-sm">
                  {[
                    ['Power', fmtW(c['gen_power'] ?? 0)],
                    ['Voltage', fmtV(c['gen_voltage'] ?? 0)],
                    ['Frequency', c['gen_frequency'] ? `${c['gen_frequency'].toFixed(2)} Hz` : '—'],
                    ['Today', `${(c['gen_day_kwh'] ?? 0).toFixed(1)} kWh`],
                    ['Total', `${(c['gen_total_kwh'] ?? 0).toFixed(1)} kWh`],
                  ].map(([label, v]) => (
                    <div>
                      <div style={{ color: 'var(--vz-ink-2)' }}>{label}</div>
                      <div class="text-xl font-semibold" style={{ color: 'var(--vz-ink)' }}>{v}</div>
                    </div>
                  ))}
                </div>
              ) : (
                <div style={{ color: 'var(--vz-ink-3)' }}>Waiting for data…</div>
              )}
            </Card>}
            <Card title="Temperatures">
              {latest ? (
                <div class="flex flex-wrap gap-x-8 gap-y-2 text-sm">
                  {[
                    ['Inverter', latest.temp],
                    ['Heatsink', c['heatsink_temp1_c'] ?? null],
                    ['Battery', c['battery_temp_c'] ?? null],
                  ].map(([label, v]) => (
                    <div>
                      <div style={{ color: 'var(--vz-ink-2)' }}>{label}</div>
                      <div class="text-xl font-semibold" style={{ color: 'var(--vz-ink)' }}>
                        {v == null ? '—' : `${v} °C`}
                      </div>
                    </div>
                  ))}
                </div>
              ) : (
                <div style={{ color: 'var(--vz-ink-3)' }}>Waiting for data…</div>
              )}
            </Card>
          </div>
        </>
      )}

      {qcModalOpen && (
        <QuickChargeModal
          targetCount={qcTargetIds.length}
          busy={qcBusy}
          error={qcError}
          onStart={startQuickCharge}
          onClose={() => setQcModalOpen(false)}
        />
      )}
    </PageShell>
  )
}
