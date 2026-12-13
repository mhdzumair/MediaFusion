import { useState, useRef } from 'react'
import { useNavigate, useLocation, useSearchParams, Link } from 'react-router-dom'
import { Sparkles, ChevronLeft, ChevronRight, Settings2, Loader2, Search, X, ArrowLeft, LayoutGrid } from 'lucide-react'
import { useMutation } from '@tanstack/react-query'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Skeleton } from '@/components/ui/skeleton'
import { Input } from '@/components/ui/input'
import { Poster } from '@/components/ui/poster'
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from '@/components/ui/select'
import { useProfiles } from '@/hooks/useProfiles'
import { useRpdb } from '@/contexts/RpdbContext'
import { useDiscoverSource, type DiscoverSource } from '@/hooks/useDiscover'
import { userMetadataApi } from '@/lib/api/user-metadata'
import { metadataApi } from '@/lib/api/metadata'
import type { DiscoverItem } from '@/lib/api/discover'
import { discoverDbKey } from '@/lib/api/discover'
import type { MDBListItem } from '@/pages/Configure/components/types'
import type { ImportProvider } from '@/lib/api/user-metadata'
import { useDebounce } from '@/hooks/useDebounce'
import { saveContentDetailReturnUrl } from '../browseNavigation'

// ─── Helpers ──────────────────────────────────────────────────────────────────

function getCurrentSeason(): { season: string; year: number } {
  const month = new Date().getMonth() + 1
  const year = new Date().getFullYear()
  let season = 'winter'
  if (month >= 4 && month <= 6) season = 'spring'
  else if (month >= 7 && month <= 9) season = 'summer'
  else if (month >= 10 && month <= 12) season = 'fall'
  return { season, year }
}

const LANG_ANY = '__any__'

function DiscoverRowPagination({
  page,
  totalPages,
  onPageChange,
  isFetching,
}: {
  page: number
  totalPages: number
  onPageChange: (page: number) => void
  isFetching?: boolean
}) {
  if (totalPages <= 1) return null

  return (
    <div className="flex items-center gap-1">
      <Button
        variant="ghost"
        size="icon"
        className="h-7 w-7"
        aria-label="Previous page"
        disabled={page <= 1 || isFetching}
        onClick={() => onPageChange(page - 1)}
      >
        <ChevronLeft className="h-4 w-4" />
      </Button>
      <span className="text-xs text-muted-foreground min-w-[4.5rem] text-center">
        {page} / {totalPages}
      </span>
      <Button
        variant="ghost"
        size="icon"
        className="h-7 w-7"
        aria-label="Next page"
        disabled={page >= totalPages || isFetching}
        onClick={() => onPageChange(page + 1)}
      >
        <ChevronRight className="h-4 w-4" />
      </Button>
    </div>
  )
}

const LANGUAGES = [
  { code: LANG_ANY, label: 'Any Language' },
  { code: 'en', label: 'English' },
  { code: 'es', label: 'Spanish' },
  { code: 'ca', label: 'Catalan' },
  { code: 'fr', label: 'French' },
  { code: 'de', label: 'German' },
  { code: 'ja', label: 'Japanese' },
  { code: 'ko', label: 'Korean' },
  { code: 'zh', label: 'Chinese (Mandarin)' },
  { code: 'hi', label: 'Hindi' },
  { code: 'pt', label: 'Portuguese' },
  { code: 'it', label: 'Italian' },
  { code: 'ar', label: 'Arabic' },
  { code: 'ru', label: 'Russian' },
  { code: 'tr', label: 'Turkish' },
  { code: 'ta', label: 'Tamil' },
  { code: 'te', label: 'Telugu' },
  { code: 'ml', label: 'Malayalam' },
  { code: 'bn', label: 'Bengali' },
  { code: 'th', label: 'Thai' },
  { code: 'pl', label: 'Polish' },
  { code: 'nl', label: 'Dutch' },
  { code: 'sv', label: 'Swedish' },
  { code: 'da', label: 'Danish' },
  { code: 'fi', label: 'Finnish' },
  { code: 'no', label: 'Norwegian' },
  { code: 'id', label: 'Indonesian' },
  { code: 'ms', label: 'Malay' },
  { code: 'vi', label: 'Vietnamese' },
  { code: 'he', label: 'Hebrew' },
  { code: 'uk', label: 'Ukrainian' },
]

const REGIONS = [
  { code: 'US', name: 'United States' },
  { code: 'GB', name: 'United Kingdom' },
  { code: 'CA', name: 'Canada' },
  { code: 'AU', name: 'Australia' },
  { code: 'IN', name: 'India' },
  { code: 'DE', name: 'Germany' },
  { code: 'FR', name: 'France' },
  { code: 'JP', name: 'Japan' },
  { code: 'KR', name: 'South Korea' },
  { code: 'BR', name: 'Brazil' },
  { code: 'MX', name: 'Mexico' },
  { code: 'ES', name: 'Spain' },
  { code: 'IT', name: 'Italy' },
  { code: 'NL', name: 'Netherlands' },
  { code: 'SE', name: 'Sweden' },
  { code: 'NO', name: 'Norway' },
  { code: 'DK', name: 'Denmark' },
  { code: 'FI', name: 'Finland' },
  { code: 'PL', name: 'Poland' },
  { code: 'AT', name: 'Austria' },
  { code: 'CH', name: 'Switzerland' },
  { code: 'BE', name: 'Belgium' },
  { code: 'PT', name: 'Portugal' },
  { code: 'AR', name: 'Argentina' },
  { code: 'CO', name: 'Colombia' },
  { code: 'CL', name: 'Chile' },
  { code: 'ZA', name: 'South Africa' },
  { code: 'NG', name: 'Nigeria' },
  { code: 'TR', name: 'Turkey' },
  { code: 'SA', name: 'Saudi Arabia' },
  { code: 'AE', name: 'United Arab Emirates' },
  { code: 'SG', name: 'Singapore' },
  { code: 'PH', name: 'Philippines' },
  { code: 'ID', name: 'Indonesia' },
  { code: 'TH', name: 'Thailand' },
  { code: 'TW', name: 'Taiwan' },
  { code: 'HK', name: 'Hong Kong' },
  { code: 'NZ', name: 'New Zealand' },
  { code: 'IE', name: 'Ireland' },
  { code: 'RU', name: 'Russia' },
]

// ─── Card ─────────────────────────────────────────────────────────────────────

interface DiscoverCardProps {
  title: string
  year?: string | number | null
  poster?: string | null
  metaId: string
  catalogType: 'movie' | 'series'
  rpdbApiKey?: string | null
  isLoading?: boolean
  isInDb?: boolean
  onClick: () => void
}

function DiscoverCard({
  title,
  year,
  poster,
  metaId,
  catalogType,
  rpdbApiKey,
  isLoading,
  isInDb,
  onClick,
}: DiscoverCardProps) {
  // For items in DB: normal Poster chain (RPDB → poster → MF endpoint).
  // For items NOT in DB: use overridePoster so MF's /poster endpoint is never hit
  // (the item hasn't been imported yet — it would always 404).
  // RPDB still works when metaId is a tt* id (in-DB items with imdb_id).
  const overridePoster = !isInDb ? (poster ?? undefined) : undefined

  return (
    <button
      type="button"
      className="relative snap-start min-w-0 w-full group cursor-pointer select-none text-left self-start rounded-lg focus-visible:ring-2 focus-visible:ring-primary"
      disabled={isLoading}
      onClick={onClick}
    >
      <div className="relative rounded-lg overflow-hidden">
        <Poster
          metaId={metaId}
          catalogType={catalogType}
          poster={poster}
          rpdbApiKey={rpdbApiKey}
          title={title}
          overridePoster={overridePoster}
          className="transition-transform duration-200 group-hover:scale-105"
        />
        {isLoading && (
          <div className="absolute inset-0 flex items-center justify-center bg-black/60 rounded-lg z-10">
            <Loader2 className="h-7 w-7 animate-spin text-white" />
          </div>
        )}
        {!isLoading && !isInDb && (
          <div className="absolute bottom-1.5 right-1.5">
            <Badge className="text-[10px] px-1.5 py-0 bg-primary/90 shadow">
              <Sparkles className="h-2.5 w-2.5 mr-0.5" /> Add
            </Badge>
          </div>
        )}
        <div className="absolute inset-0 bg-black/0 group-hover:bg-black/25 transition-colors rounded-lg" />
      </div>
      <p className="mt-1.5 text-xs font-medium line-clamp-2 leading-tight">{title}</p>
      {year && <p className="text-[11px] text-muted-foreground">{year}</p>}
    </button>
  )
}

interface Section {
  id: string
  title: string
  source: DiscoverSource
}

interface DiscoverRowProps extends Section {
  page: number
  expanded: boolean
  onExpand: () => void
  onPageChange: (page: number) => void
  onImport: (item: DiscoverItem) => void
  loadingKey?: string | null
  rpdbApiKey?: string | null
  onNavigate: (mediaId: number, mediaType: string) => void
}

function DiscoverRow({
  title,
  source,
  page,
  expanded,
  onExpand,
  onPageChange,
  onImport,
  loadingKey,
  rpdbApiKey,
  onNavigate,
}: DiscoverRowProps) {
  const scrollRef = useRef<HTMLDivElement>(null)
  const query = useDiscoverSource(source, page)
  const items = query.data?.items ?? []
  const totalPages = Math.min(query.data?.total_pages ?? 1, 500)
  const scroll = (direction: number) => {
    const el = scrollRef.current
    if (el) el.scrollBy({ left: direction * el.clientWidth * 0.9, behavior: 'smooth' })
  }
  const layout = expanded
    ? 'grid grid-cols-2 min-[380px]:grid-cols-3 sm:grid-cols-4 lg:grid-cols-5 xl:grid-cols-6 gap-x-3 gap-y-5'
    : 'grid grid-flow-col auto-cols-[120px] sm:auto-cols-[148px] gap-3 overflow-x-auto snap-x pb-2'
  const pagination = (
    <DiscoverRowPagination
      page={page}
      totalPages={totalPages}
      onPageChange={onPageChange}
      isFetching={query.isFetching}
    />
  )
  return (
    <section className="min-w-0 space-y-3" aria-label={title}>
      <div className="flex items-center justify-between flex-wrap gap-2">
        <h3 className="text-base font-semibold tracking-tight">{title}</h3>
        {expanded
          ? pagination
          : items.length > 0 && (
              <div className="flex items-center gap-1">
                <Button variant="ghost" size="sm" onClick={onExpand} aria-label={`View all ${title}`}>
                  <LayoutGrid className="size-4" /> View all
                </Button>
                <Button
                  variant="outline"
                  size="icon"
                  className="hidden sm:flex size-8"
                  aria-label={`Scroll ${title} left`}
                  onClick={() => scroll(-1)}
                >
                  <ChevronLeft />
                </Button>
                <Button
                  variant="outline"
                  size="icon"
                  className="hidden sm:flex size-8"
                  aria-label={`Scroll ${title} right`}
                  onClick={() => scroll(1)}
                >
                  <ChevronRight />
                </Button>
              </div>
            )}
      </div>
      {query.isError ? (
        <div className="flex items-center gap-3 text-sm text-muted-foreground" role="alert">
          Could not load this section.
          <Button variant="outline" size="sm" onClick={() => query.refetch()}>
            Retry
          </Button>
        </div>
      ) : !query.isLoading && !items.length ? (
        <p role="status" className="rounded-lg border border-dashed p-4 text-sm text-muted-foreground">
          {totalPages > 1
            ? 'No matches on this page. Try another page or change the filters.'
            : 'No matches for these filters.'}
        </p>
      ) : (
        <div ref={scrollRef} className={layout}>
          {query.isLoading &&
            Array.from({ length: 8 }, (_, i) => <Skeleton key={i} className="aspect-[2/3] w-full rounded-lg" />)}
          {items.map((item, i) => {
            const key = discoverDbKey(item)
            const entry = query.data?.db_index?.[key]
            const isList = source.kind === 'mdblist'
            return (
              <DiscoverCard
                key={`${key}:${i}`}
                title={item.title}
                year={item.year}
                poster={item.poster}
                metaId={entry?.imdb_id || (isList ? item.external_id : key)}
                catalogType={item.media_type === 'movie' ? 'movie' : 'series'}
                rpdbApiKey={entry?.imdb_id || isList ? rpdbApiKey : null}
                isLoading={loadingKey === key}
                isInDb={!!entry}
                onClick={() => (entry ? onNavigate(entry.id, item.media_type) : onImport(item))}
              />
            )
          })}
        </div>
      )}
      {expanded && items.length > 6 && totalPages > 1 && <div className="flex justify-center">{pagination}</div>}
    </section>
  )
}

// ─── Main Tab ─────────────────────────────────────────────────────────────────

export function DiscoverTab() {
  const navigate = useNavigate()
  const location = useLocation()
  const { rpdbApiKey } = useRpdb()

  const { data: profiles, isLoading } = useProfiles()
  const defaultProfile = profiles?.find((p) => p.is_default) ?? profiles?.[0]
  const config = (
    defaultProfile as
      | { config?: { tmdb?: { ak?: string }; tvdb?: { ak?: string }; mdb?: { ak?: string; l?: MDBListItem[] } } }
      | undefined
  )?.config

  // Discover auto-enables based on which keys the user has configured — no separate toggle.
  const hasKey = !!config?.tmdb?.ak
  const hasTvdbKey = !!config?.tvdb?.ak
  const mdbLists = config?.mdb?.l ?? []
  const hasMdbKey = !!config?.mdb?.ak
  const hasAnySource = hasKey || hasTvdbKey || hasMdbKey || mdbLists.length > 0

  const [params, setParams] = useSearchParams()
  const resultsRef = useRef<HTMLDivElement>(null)
  const [loadingKey, setLoadingKey] = useState<string | null>(null)
  const region = REGIONS.find((r) => r.code === params.get('d_region'))?.code ?? 'US'
  const language = hasKey ? (LANGUAGES.find((l) => l.code === params.get('d_lang'))?.code ?? LANG_ANY) : LANG_ANY
  const lang = language === LANG_ANY ? undefined : language
  const type = params.get('d_type')
  const mediaFilter = type === 'movie' || type === 'tv' ? type : 'all'
  const searchInput = hasKey ? (params.get('d_q') ?? '') : ''
  const query = useDebounce(searchInput.trim(), 350)
  const page = Math.min(500, Math.max(1, Number.parseInt(params.get('d_page') ?? '', 10) || 1))
  const { season, year } = getCurrentSeason()

  const update = (changes: Record<string, string | undefined>, replace = true) => {
    const next = new URLSearchParams(params)
    next.set('tab', 'discover')
    next.delete('d_page')
    for (const [key, value] of Object.entries(changes)) {
      if (value) next.set(key, value)
      else next.delete(key)
    }
    setParams(next, { replace })
  }

  const sections: Section[] = []
  if (hasKey) {
    if (!lang)
      sections.push({
        id: 'trending',
        title: 'Trending This Week',
        source: { kind: 'trending', mediaType: mediaFilter, window: 'week' },
      })
    for (const mediaType of ['movie', 'tv'] as const) {
      if (mediaFilter !== 'all' && mediaType !== mediaFilter) continue
      const label = mediaType === 'movie' ? 'Movies' : 'Series'
      const list = (listKind: 'popular' | 'top_rated' | 'now_playing' | 'upcoming', title: string) =>
        sections.push({
          id: `${mediaType}-${listKind}`,
          title,
          source: { kind: 'list', listKind, mediaType, region, language: lang },
        })
      list('popular', `Popular ${label}`)
      list('top_rated', `Top Rated ${label}`)
      if (mediaType === 'movie') {
        list('now_playing', 'Now Playing')
        list('upcoming', 'Upcoming Movies')
      }
      sections.push({
        id: `${mediaType}-netflix`,
        title: `New on Netflix (${label})`,
        source: { kind: 'providerFeed', mediaType, region, providerId: 8, language: lang },
      })
      if (mediaType === 'movie')
        sections.push({
          id: 'movie-prime',
          title: 'New on Prime Video (Movies)',
          source: { kind: 'providerFeed', mediaType, region, providerId: 9, language: lang },
        })
    }
  }

  // These feeds cannot guarantee a title's original language.
  if (!lang) {
    if (mediaFilter !== 'movie') {
      sections.push({ id: 'anime', title: 'Trending Anime', source: { kind: 'anime', animeKind: 'trending' } })
      sections.push({
        id: 'season',
        title: `This Season — ${season.charAt(0).toUpperCase() + season.slice(1)} ${year}`,
        source: { kind: 'anime', animeKind: 'seasonal', season, year },
      })
      if (hasTvdbKey)
        sections.push({ id: 'tvdb-tv', title: 'Popular Series (TVDB)', source: { kind: 'tvdb', mediaType: 'tv' } })
    }
    if (hasTvdbKey && mediaFilter !== 'tv')
      sections.push({ id: 'tvdb-movie', title: 'Popular Movies (TVDB)', source: { kind: 'tvdb', mediaType: 'movie' } })
    if (hasMdbKey)
      for (const list of mdbLists) {
        const catalogType = list.ct === 'movie' ? 'movie' : 'series'
        if (mediaFilter !== 'all' && (mediaFilter === 'movie') !== (catalogType === 'movie')) continue
        sections.push({
          id: `mdb-${catalogType}-${list.i}`,
          title: `${list.t} (MDBList)`,
          source: { kind: 'mdblist', catalogType, listId: list.i },
        })
      }
  }
  const section = sections.find((s) => s.id === params.get('d_section'))
  const search: Section | undefined = query
    ? {
        id: 'search',
        title: `Results for “${query}”`,
        source: { kind: 'search', query, mediaType: mediaFilter, language: lang },
      }
    : undefined
  const focused = search ?? section
  const showSection = (id?: string) => {
    update({ d_section: id }, false)
    resultsRef.current?.scrollIntoView({ block: 'start' })
  }
  const hasFilters = searchInput || lang || mediaFilter !== 'all' || region !== 'US' || section

  const importMutation = useMutation({
    mutationFn: async (item: DiscoverItem) => {
      const imported = await userMetadataApi.importFromExternal({
        provider: item.provider as ImportProvider,
        external_id: item.external_id,
        media_type: item.media_type === 'series' ? 'series' : 'movie',
        is_public: true,
      })
      try {
        await metadataApi.refreshMetadata(imported.id, item.media_type === 'series' ? 'series' : 'movie')
      } catch {
        /* non-blocking */
      }
      return { id: imported.id, mediaType: item.media_type }
    },
    onMutate: (item) => setLoadingKey(discoverDbKey(item)),
    onSettled: () => setLoadingKey(null),
    onSuccess: ({ id, mediaType }) => {
      saveContentDetailReturnUrl(location.pathname, location.search, 'Discover')
      navigate(`/dashboard/content/${mediaType}/${id}?scraping=1`)
    },
  })

  const handleNavigate = (mediaId: number, mediaType: string) => {
    saveContentDetailReturnUrl(location.pathname, location.search, 'Discover')
    navigate(`/dashboard/content/${mediaType}/${mediaId}`)
  }

  const rowProps = {
    onImport: (item: DiscoverItem) => importMutation.mutate(item),
    loadingKey,
    rpdbApiKey,
    onNavigate: handleNavigate,
  }

  if (isLoading) return <Skeleton className="h-40 w-full" />

  if (!hasAnySource) {
    return (
      <div className="flex flex-col items-center justify-center gap-4 py-20 text-center">
        <Sparkles className="h-12 w-12 text-muted-foreground/40" />
        <h2 className="text-xl font-semibold">Configure a Source to Discover</h2>
        <p className="text-muted-foreground max-w-sm">
          Add a TMDB, TVDB, or MDBList API key in Settings → External Services to browse trending movies, new releases,
          and more.
        </p>
        <Button asChild>
          <Link to="/dashboard/configure">
            <Settings2 className="mr-2 h-4 w-4" />
            Open Settings
          </Link>
        </Button>
      </div>
    )
  }

  return (
    <div className="space-y-6">
      <div className="space-y-3 rounded-xl border bg-card p-3 sm:p-4">
        <div className="flex flex-wrap items-center justify-between gap-1">
          <div className="flex rounded-lg bg-muted p-1" role="group" aria-label="Content type">
            {(
              [
                ['all', 'All'],
                ['movie', 'Movies'],
                ['tv', 'Series'],
              ] as const
            ).map(([value, label]) => (
              <Button
                key={value}
                size="sm"
                variant={mediaFilter === value ? 'default' : 'ghost'}
                aria-pressed={mediaFilter === value}
                onClick={() => update({ d_type: value === 'all' ? undefined : value, d_section: undefined })}
              >
                {label}
              </Button>
            ))}
          </div>
          {hasFilters && (
            <Button
              variant="ghost"
              size="sm"
              aria-label="Reset filters"
              onClick={() =>
                update({
                  d_type: undefined,
                  d_lang: undefined,
                  d_region: undefined,
                  d_section: undefined,
                  d_q: undefined,
                })
              }
            >
              <span className="sm:hidden">Reset</span>
              <span className="hidden sm:inline">Reset filters</span>
            </Button>
          )}
        </div>
        {hasKey && (
          <div className="relative">
            <Search className="absolute left-3 top-1/2 -translate-y-1/2 size-4 text-muted-foreground pointer-events-none" />
            <Input
              aria-label="Search titles"
              value={searchInput}
              onChange={(e) => update({ d_q: e.target.value, d_section: undefined })}
              placeholder="Search movies and series…"
              className="pl-9 pr-10 h-10"
            />
            {searchInput && (
              <button
                aria-label="Clear search"
                className="absolute right-2 top-1/2 -translate-y-1/2 p-1"
                onClick={() => update({ d_q: undefined })}
              >
                <X className="size-4" />
              </button>
            )}
          </div>
        )}
        <div className="flex flex-wrap gap-3">
          {hasKey && (
            <div className="flex-1 min-w-[125px] space-y-1">
              <span className="text-xs font-medium text-muted-foreground">Original language</span>
              <Select
                value={language}
                onValueChange={(v) =>
                  update({
                    d_lang: v === LANG_ANY ? undefined : v,
                    d_section:
                      section && ['list', 'providerFeed'].includes(section.source.kind) ? section.id : undefined,
                  })
                }
              >
                <SelectTrigger aria-label="Original language">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent className="max-h-72">
                  {LANGUAGES.map((l) => (
                    <SelectItem key={l.code} value={l.code}>
                      {l.label}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>
          )}
          {hasKey && !searchInput && (
            <div className="flex-1 min-w-[125px] space-y-1">
              <span className="text-xs font-medium text-muted-foreground">Availability region</span>
              <Select value={region} onValueChange={(v) => update({ d_region: v })}>
                <SelectTrigger aria-label="Availability region">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent className="max-h-72">
                  {REGIONS.map((r) => (
                    <SelectItem key={r.code} value={r.code}>
                      {r.name}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>
          )}
          {!searchInput && sections.length > 0 && (
            <div className="flex-[2] min-w-[min(220px,100%)] space-y-1">
              <span className="text-xs font-medium text-muted-foreground">Collection</span>
              <Select value={section?.id ?? 'all'} onValueChange={(v) => showSection(v === 'all' ? undefined : v)}>
                <SelectTrigger aria-label="Collection">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent className="max-h-80">
                  <SelectItem value="all">All collections</SelectItem>
                  {sections.map((s) => (
                    <SelectItem key={s.id} value={s.id}>
                      {s.title}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>
          )}
        </div>
        {lang && (
          <p className="text-xs text-muted-foreground">
            Only TMDB titles originally in {LANGUAGES.find((l) => l.code === lang)?.label} are shown.
          </p>
        )}
      </div>
      <div ref={resultsRef} className="min-w-0 space-y-8 scroll-mt-20">
        {section && !search && (
          <Button variant="outline" size="sm" onClick={() => showSection()}>
            <ArrowLeft className="size-4" /> All collections
          </Button>
        )}
        {importMutation.isError && (
          <p role="alert" className="text-sm text-destructive">
            Could not import this title. Please try again.
          </p>
        )}
        {!focused && !sections.length && (
          <p role="status">No collections available for this type. Try another filter.</p>
        )}
        {(focused ? [focused] : sections).map((row) => (
          <DiscoverRow
            key={JSON.stringify([row.id, row.source, focused ? page : 0])}
            {...row}
            {...rowProps}
            page={focused ? page : 1}
            expanded={!!focused}
            onExpand={() => showSection(row.id)}
            onPageChange={(next) => {
              update({ d_page: String(next) })
              resultsRef.current?.scrollIntoView({ block: 'start' })
            }}
          />
        ))}
      </div>
    </div>
  )
}
