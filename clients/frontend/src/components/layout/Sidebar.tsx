import { useMemo } from 'react'
import { Link, useLocation } from 'react-router-dom'
import { useQuery } from '@tanstack/react-query'
import {
  LayoutDashboard,
  Settings,
  Library,
  Sparkles,
  Rss,
  FileInput,
  Database,
  Shield,
  BarChart3,
  Users,
  GitPullRequest,
  X,
  Link as LinkIcon,
  HardDrive,
  Radio,
  FilePlus2,
  UserCog,
  Bug,
  Activity,
  Workflow,
  Ban,
  Tags,
} from 'lucide-react'
import { Button } from '@/components/ui/button'
import { Logo } from '@/components/ui/logo'
import { ScrollArea } from '@/components/ui/scroll-area'
import { useAuth } from '@/contexts/AuthContext'
import { useInstance } from '@/contexts/InstanceContext'
import { getAppConfig } from '@/lib/api/instance'
import { cn } from '@/lib/utils'
import type { UserRole } from '@/types'

interface SidebarProps {
  open?: boolean
  onClose?: () => void
}

interface NavItem {
  title: string
  href: string
  icon: React.ElementType
  requiredRole?: UserRole
  /** If set, hide this item when the given content import key is disabled. */
  hideWhenImportDisabled?: string
}

const userNavItems: NavItem[] = [
  { title: 'Dashboard', href: '/dashboard', icon: LayoutDashboard },
  { title: 'Configure', href: '/dashboard/configure', icon: Settings },
  { title: 'Integrations', href: '/dashboard/integrations', icon: LinkIcon },
  { title: 'Library', href: '/dashboard/library?tab=browse', icon: Library },
  { title: 'Discover', href: '/dashboard/library?tab=discover', icon: Sparkles },
  { title: 'Content Import', href: '/dashboard/content-import', icon: FileInput },
  { title: 'Metadata Creator', href: '/dashboard/metadata-creator', icon: FilePlus2 },
  { title: 'IPTV Sources', href: '/dashboard/iptv-sources', icon: Radio, hideWhenImportDisabled: 'iptv' },
  { title: 'Contributions', href: '/dashboard/contributions', icon: GitPullRequest },
  { title: 'RSS Manager', href: '/dashboard/rss', icon: Rss },
  { title: 'Account Settings', href: '/dashboard/settings', icon: UserCog },
]

const modNavItems: NavItem[] = [
  { title: 'Moderator', href: '/dashboard/moderator', icon: Shield, requiredRole: 'moderator' },
]

const adminNavItems: NavItem[] = [
  { title: 'Metrics', href: '/dashboard/metrics', icon: BarChart3, requiredRole: 'admin' },
  { title: 'Users', href: '/dashboard/users', icon: Users, requiredRole: 'admin' },
  { title: 'Database', href: '/dashboard/database', icon: Database, requiredRole: 'admin' },
  { title: 'Task Management', href: '/dashboard/tasks', icon: Workflow, requiredRole: 'admin' },
  { title: 'Cache Manager', href: '/dashboard/cache', icon: HardDrive, requiredRole: 'admin' },
  { title: 'Exceptions', href: '/dashboard/exceptions', icon: Bug, requiredRole: 'admin' },
  { title: 'Request Metrics', href: '/dashboard/request-metrics', icon: Activity, requiredRole: 'admin' },
  { title: 'Keyword Filters', href: '/dashboard/keyword-filters', icon: Ban, requiredRole: 'admin' },
  { title: 'Genres', href: '/dashboard/genres', icon: Tags, requiredRole: 'admin' },
]

function SectionLabel({ children }: { children: React.ReactNode }) {
  return (
    <div className="flex items-center gap-2 px-3 py-2 mt-6 mb-2">
      <div className="h-px flex-1 bg-border/50" />
      <span className="text-[10px] font-semibold uppercase tracking-wider text-muted-foreground/60">{children}</span>
      <div className="h-px flex-1 bg-border/50" />
    </div>
  )
}

export function Sidebar({ open, onClose }: SidebarProps) {
  const location = useLocation()
  const { hasMinimumRole } = useAuth()
  const { instanceInfo } = useInstance()

  const { data: appConfig } = useQuery({
    queryKey: ['appConfig'],
    queryFn: getAppConfig,
    staleTime: 5 * 60 * 1000,
  })

  const disabledTypes = useMemo(() => new Set(appConfig?.disabled_content_types ?? []), [appConfig])

  const isActive = (href: string) => {
    if (href === '/dashboard') {
      return location.pathname === '/dashboard'
    }
    if (href.startsWith('/dashboard/library?')) {
      const tab = new URLSearchParams(location.search).get('tab') ?? sessionStorage.getItem('library_active_tab')
      return location.pathname === '/dashboard/library' && href.endsWith('=discover') === (tab === 'discover')
    }
    return location.pathname.startsWith(href)
  }

  const filterItems = (items: NavItem[]) => {
    return items.filter((item) => {
      if (item.requiredRole && !hasMinimumRole(item.requiredRole)) return false
      if (item.hideWhenImportDisabled && disabledTypes.has(item.hideWhenImportDisabled)) return false
      return true
    })
  }

  const NavLink = ({ item }: { item: NavItem }) => (
    <Link
      to={item.href}
      onClick={onClose}
      className={cn(
        'group flex items-center gap-3 rounded-md px-3 py-2 text-sm font-medium transition-all duration-200',
        isActive(item.href)
          ? 'bg-primary/10 text-primary border-l-2 border-primary ml-[-1px]'
          : 'text-muted-foreground hover:bg-accent hover:text-foreground',
      )}
    >
      <item.icon
        className={cn('h-4 w-4 transition-colors', isActive(item.href) ? 'text-primary' : 'group-hover:text-primary')}
      />
      {item.title}
    </Link>
  )

  const sidebarContent = (
    <div className="flex min-h-0 h-full flex-col">
      {/* Mobile header */}
      <div className="shrink-0 flex items-center justify-between p-4 md:hidden border-b border-border/40">
        <div className="flex items-center gap-2">
          <Logo size="md" />
          <span className="font-display font-semibold text-lg">Menu</span>
        </div>
        <Button variant="ghost" size="icon" onClick={onClose}>
          <X className="h-5 w-5" />
        </Button>
      </div>

      <ScrollArea className="min-h-0 flex-1">
        <div className="px-3 py-4">
          <div className="space-y-1">
            {filterItems(userNavItems).map((item) => (
              <NavLink key={item.href} item={item} />
            ))}
          </div>

          {hasMinimumRole('moderator') && (
            <>
              <SectionLabel>Moderation</SectionLabel>
              <div className="space-y-1">
                {filterItems(modNavItems).map((item) => (
                  <NavLink key={item.href} item={item} />
                ))}
              </div>
            </>
          )}

          {hasMinimumRole('admin') && (
            <>
              <SectionLabel>Administration</SectionLabel>
              <div className="space-y-1">
                {filterItems(adminNavItems).map((item) => (
                  <NavLink key={item.href} item={item} />
                ))}
              </div>
            </>
          )}
        </div>
      </ScrollArea>

      {/* Footer */}
      <div className="shrink-0 border-t border-border/40 px-4 py-2 space-y-1.5">
        <div className="flex items-center justify-center gap-3 text-[10px] text-muted-foreground/60">
          <Link to="/privacy" onClick={onClose} className="hover:text-primary transition-colors">
            Privacy
          </Link>
          <span>·</span>
          <Link to="/terms" onClick={onClose} className="hover:text-primary transition-colors">
            Terms
          </Link>
          <span>·</span>
          <Link to="/dmca" onClick={onClose} className="hover:text-primary transition-colors">
            DMCA
          </Link>
        </div>
        <div className="flex items-center justify-center gap-2 text-xs text-muted-foreground">
          <div className="h-1.5 w-1.5 rounded-full bg-primary animate-pulse" />
          <Link
            to="/release-notes"
            onClick={onClose}
            className="hover:text-primary transition-colors underline-offset-2 hover:underline"
          >
            v{instanceInfo?.version || '...'}
          </Link>
        </div>
      </div>
    </div>
  )

  return (
    <>
      {/* Mobile overlay */}
      {open && <div className="fixed inset-0 z-40 bg-background/80 backdrop-blur-sm md:hidden" onClick={onClose} />}

      {/* Mobile sidebar */}
      <aside
        className={cn(
          'fixed inset-y-0 left-0 z-50 w-72 transform transition-transform duration-300 ease-out md:hidden',
          'bg-card border-r border-border/40',
          open ? 'translate-x-0' : '-translate-x-full',
        )}
      >
        {sidebarContent}
      </aside>

      {/* Desktop sidebar */}
      <aside className="hidden md:fixed md:top-14 md:bottom-0 md:left-0 md:flex md:w-64 md:flex-col z-30">
        <div className="flex min-h-0 flex-1 flex-col overflow-hidden bg-card/50 backdrop-blur-sm border-r border-border/40">
          {sidebarContent}
        </div>
      </aside>
    </>
  )
}
