import { useState, useEffect } from 'react'
import { useSearchParams, Link } from 'react-router-dom'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { Card, CardContent } from '@/components/ui/card'
import { Button } from '@/components/ui/button'
import {
  Compass,
  Bookmark,
  History,
  Library,
  Cloud,
  Settings2,
  Loader2,
  ShieldAlert,
  Sparkles,
  EyeOff,
} from 'lucide-react'
import {
  BrowseTab,
  DiscoverTab,
  MyLibraryTab,
  HistoryTab,
  WatchlistTab,
  BlockedLibraryTab,
  NsfwReviewTab,
} from './tabs'
import { useProfiles } from '@/hooks/useProfiles'
import { useRole } from '@/hooks/useRole'

// Storage key for persisting library tab
const LIBRARY_TAB_KEY = 'library_active_tab'

export function LibraryPage() {
  const [searchParams, setSearchParams] = useSearchParams()
  const { data: profiles, isLoading: profilesLoading } = useProfiles()
  const { isAdmin, isModerator } = useRole()
  const hasStreamingProvider = profiles?.some((p) => p.streaming_providers?.has_streaming_provider) ?? false

  // Admins see all restricted content; moderators see keyword-only blocks.
  const isBlockedView = searchParams.get('blocked') === 'true' && isModerator
  // NSFW review view: ?nsfw=true (admin only)
  const isNsfwView = searchParams.get('nsfw') === 'true' && isAdmin

  // Strip NSFW view param for non-admins (e.g. moderators with a bookmarked URL)
  useEffect(() => {
    if (isAdmin || searchParams.get('nsfw') !== 'true') return
    setSearchParams(
      (prev) => {
        if (prev.get('nsfw') !== 'true') return prev
        const params = new URLSearchParams(prev)
        params.delete('nsfw')
        params.delete('n_filter')
        params.delete('n_page')
        params.delete('n_page_size')
        return params
      },
      { replace: true },
    )
  }, [isAdmin, searchParams, setSearchParams])

  // Get initial tab from URL or session storage
  const urlTab = searchParams.get('tab')
  const storedTab = sessionStorage.getItem(LIBRARY_TAB_KEY)

  const [activeTab, setActiveTab] = useState(urlTab || storedTab || 'browse')

  // Update URL and storage when tab changes (user clicked a tab)
  const handleTabChange = (tab: string) => {
    setActiveTab(tab)
    setSearchParams(
      (prev) => {
        const params = new URLSearchParams(prev)
        params.set('tab', tab)
        return params
      },
      { replace: true },
    )
  }

  // Sync with URL tab param changes
  const explicitTab = searchParams.get('tab')
  const [prevExplicitTab, setPrevExplicitTab] = useState(explicitTab)
  if (explicitTab && explicitTab !== prevExplicitTab) {
    setPrevExplicitTab(explicitTab)
    setActiveTab(explicitTab)
  }

  // Persist active tab to sessionStorage
  useEffect(() => {
    sessionStorage.setItem(LIBRARY_TAB_KEY, activeTab)
  }, [activeTab])

  if (profilesLoading) {
    return (
      <div className="flex items-center justify-center min-h-[60vh]">
        <Loader2 className="h-8 w-8 animate-spin text-muted-foreground" />
      </div>
    )
  }

  // Moderation blocked-content view — no debrid requirement
  if (isBlockedView) {
    return (
      <div className="space-y-6 p-6 max-w-screen-xl mx-auto">
        <div className="space-y-2 animate-fade-in">
          <div className="flex items-center justify-between">
            <div className="flex items-center gap-3">
              <div className="p-2 rounded-md bg-destructive/10 border border-destructive/20">
                <ShieldAlert className="h-5 w-5 text-destructive" />
              </div>
              <div>
                <h1 className="font-display text-3xl font-semibold tracking-tight">Blocked Content</h1>
                <p className="text-muted-foreground text-sm">{isAdmin ? 'Admin view' : 'Keyword-blocked content'}</p>
              </div>
            </div>
            <Button
              variant="outline"
              size="sm"
              className="rounded-xl"
              onClick={() =>
                setSearchParams(
                  (prev) => {
                    const params = new URLSearchParams(prev)
                    params.delete('blocked')
                    return params
                  },
                  { replace: true },
                )
              }
            >
              ← Back to Library
            </Button>
          </div>
        </div>
        <BlockedLibraryTab />
      </div>
    )
  }

  // NSFW review view — admin only
  if (isNsfwView) {
    return (
      <div className="space-y-6 p-6 max-w-screen-xl mx-auto">
        <div className="space-y-2 animate-fade-in">
          <div className="flex items-center justify-between">
            <div className="flex items-center gap-3">
              <div className="p-2 rounded-md bg-destructive/10 border border-destructive/20">
                <EyeOff className="h-5 w-5 text-destructive" />
              </div>
              <div>
                <h1 className="font-display text-3xl font-semibold tracking-tight">NSFW Review</h1>
                <p className="text-muted-foreground text-sm">Posters flagged by the AI classifier</p>
              </div>
            </div>
            <Button
              variant="outline"
              size="sm"
              className="rounded-xl"
              onClick={() =>
                setSearchParams(
                  (prev) => {
                    const params = new URLSearchParams(prev)
                    params.delete('nsfw')
                    return params
                  },
                  { replace: true },
                )
              }
            >
              ← Back to Library
            </Button>
          </div>
        </div>
        <NsfwReviewTab />
      </div>
    )
  }

  if (!hasStreamingProvider) {
    return (
      <div className="space-y-6 p-6 max-w-screen-xl mx-auto">
        <div className="space-y-2 animate-fade-in">
          <div className="flex items-center gap-3">
            <div className="p-2 rounded-md bg-primary/10 border border-primary/20">
              <Library className="h-5 w-5 text-primary" />
            </div>
            <h1 className="font-display text-3xl font-semibold tracking-tight">Library</h1>
          </div>
        </div>
        <Card className="max-w-lg mx-auto mt-12">
          <CardContent className="flex flex-col items-center gap-4 py-10 text-center">
            <Settings2 className="h-12 w-12 text-muted-foreground/50" />
            <h2 className="text-xl font-semibold">Streaming Provider Required</h2>
            <p className="text-muted-foreground max-w-sm">
              Configure a profile with at least one streaming provider to access library content.
            </p>
            <div className="flex flex-wrap justify-center gap-2">
              <Button asChild>
                <Link to="/dashboard/configure">Configure a Profile</Link>
              </Button>
              {isModerator && (
                <Button
                  variant="outline"
                  className="gap-2 border-destructive/30 text-destructive hover:bg-destructive/10 hover:text-destructive"
                  onClick={() =>
                    setSearchParams(
                      (prev) => {
                        const params = new URLSearchParams(prev)
                        params.set('blocked', 'true')
                        return params
                      },
                      { replace: true },
                    )
                  }
                >
                  <ShieldAlert className="h-4 w-4" />
                  Blocked Content
                </Button>
              )}
            </div>
          </CardContent>
        </Card>
      </div>
    )
  }

  return (
    <div className="space-y-6 sm:p-6 max-w-screen-xl mx-auto">
      {/* Header */}
      <div className="space-y-2 animate-fade-in">
        <div className="flex items-center justify-between">
          <div className="flex items-center gap-3">
            <div className="p-2 rounded-md bg-primary/10 border border-primary/20">
              {activeTab === 'discover' ? (
                <Sparkles className="h-5 w-5 text-primary" />
              ) : (
                <Library className="h-5 w-5 text-primary" />
              )}
            </div>
            <div>
              <h1 className="font-display text-3xl font-semibold tracking-tight">
                {activeTab === 'discover' ? 'Discover' : 'Library'}
              </h1>
              <p className="text-muted-foreground text-sm">
                {activeTab === 'discover'
                  ? 'Find movies and series to add to your library'
                  : 'Browse, discover and manage your content collection'}
              </p>
            </div>
          </div>

          <div className="flex items-center gap-2">
            {isAdmin && (
              <Button
                variant="outline"
                size="sm"
                className="rounded-xl gap-2 border-destructive/20 text-destructive/80 hover:bg-destructive/10 hover:text-destructive"
                onClick={() =>
                  setSearchParams(
                    (prev) => {
                      const params = new URLSearchParams(prev)
                      params.set('nsfw', 'true')
                      return params
                    },
                    { replace: true },
                  )
                }
              >
                <EyeOff className="h-4 w-4" />
                NSFW Review
              </Button>
            )}

            {/* Moderator/admin shortcut to blocked content */}
            {isModerator && (
              <Button
                variant="outline"
                size="sm"
                className="rounded-xl gap-2 border-destructive/30 text-destructive hover:bg-destructive/10 hover:text-destructive"
                onClick={() =>
                  setSearchParams(
                    (prev) => {
                      const params = new URLSearchParams(prev)
                      params.set('blocked', 'true')
                      return params
                    },
                    { replace: true },
                  )
                }
              >
                <ShieldAlert className="h-4 w-4" />
                Blocked
              </Button>
            )}
          </div>
        </div>
      </div>

      {/* Tabs */}
      <Tabs value={activeTab} onValueChange={handleTabChange} className="space-y-6">
        <TabsList className="flex w-full max-w-2xl overflow-x-auto overflow-y-hidden animate-fade-in animate-delay-100">
          <TabsTrigger
            value="browse"
            className="flex-1 data-[state=active]:bg-primary data-[state=active]:text-primary-foreground"
          >
            <Compass className="h-4 w-4 sm:mr-2" />
            <span className="hidden sm:inline">Browse</span>
          </TabsTrigger>
          <TabsTrigger
            value="discover"
            className="flex-1 data-[state=active]:bg-primary data-[state=active]:text-primary-foreground"
          >
            <Sparkles className="h-4 w-4 sm:mr-2" />
            <span className="ml-1 sm:ml-0">Discover</span>
          </TabsTrigger>
          <TabsTrigger
            value="library"
            className="flex-1 data-[state=active]:bg-primary data-[state=active]:text-primary-foreground"
          >
            <Bookmark className="h-4 w-4 sm:mr-2" />
            <span className="hidden sm:inline">My Library</span>
          </TabsTrigger>
          <TabsTrigger
            value="watchlist"
            className="flex-1 data-[state=active]:bg-primary data-[state=active]:text-primary-foreground"
          >
            <Cloud className="h-4 w-4 sm:mr-2" />
            <span className="hidden sm:inline">Watchlist</span>
          </TabsTrigger>
          <TabsTrigger
            value="history"
            className="flex-1 data-[state=active]:bg-primary data-[state=active]:text-primary-foreground"
          >
            <History className="h-4 w-4 sm:mr-2" />
            <span className="hidden sm:inline">History</span>
          </TabsTrigger>
        </TabsList>

        <TabsContent value="browse" className="space-y-6 mt-0 animate-fade-in">
          <BrowseTab />
        </TabsContent>

        <TabsContent value="discover" className="space-y-6 mt-0 animate-fade-in">
          <DiscoverTab />
        </TabsContent>

        <TabsContent value="library" className="space-y-6 mt-0 animate-fade-in">
          <MyLibraryTab />
        </TabsContent>

        <TabsContent value="watchlist" className="space-y-6 mt-0 animate-fade-in">
          <WatchlistTab />
        </TabsContent>

        <TabsContent value="history" className="space-y-6 mt-0 animate-fade-in">
          <HistoryTab />
        </TabsContent>
      </Tabs>
    </div>
  )
}
