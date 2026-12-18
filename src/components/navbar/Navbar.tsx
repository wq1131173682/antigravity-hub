import { LayoutDashboard, Users, Settings } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { useConfigStore } from '../../stores/useConfigStore';
import { isLinux } from '../../utils/env';
import { NavLogo } from './NavLogo';
import { NavMenu } from './NavMenu';
import { NavSettings } from './NavSettings';
import type { NavItem } from './constants';

/**
 * Navbar 主组件
 * 
 * 职责: 只负责布局和状态管理,不处理响应式细节
 * 响应式逻辑由各个子组件独立处理
 */
function Navbar() {
    const { t } = useTranslation();
    const { config, saveConfig } = useConfigStore();

    // 创建导航项(包含翻译后的标签)
    const navItems: NavItem[] = [
        { path: '/', label: t('nav.dashboard'), icon: LayoutDashboard, priority: 'high' },
        { path: '/accounts', label: t('nav.accounts'), icon: Users, priority: 'high' },
        { path: '/settings', label: t('nav.settings'), icon: Settings, priority: 'high' },
    ];

    // `theme` is tri-state ('light' | 'dark' | 'system'). Resolve 'system'
    // against the OS preference so the icon/title describe what the user is
    // actually looking at, and so the toggle flips away from that instead of
    // silently converting "follow the OS" into an explicit light theme.
    const resolvedTheme: 'light' | 'dark' = config?.theme === 'system'
        ? (window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light')
        : (config?.theme === 'dark' ? 'dark' : 'light');

    // 主题切换逻辑(带 View Transition 动画)
    const toggleTheme = async (event: React.MouseEvent<HTMLButtonElement>) => {
        if (!config) return;

        const newTheme = resolvedTheme === 'light' ? 'dark' : 'light';

        // Use View Transition API if supported, but skip on Linux (may cause crash)
        // and when the user asked for reduced motion.
        const prefersReducedMotion = window.matchMedia('(prefers-reduced-motion: reduce)').matches;
        if ('startViewTransition' in document && !isLinux() && !prefersReducedMotion) {
            const x = event.clientX;
            const y = event.clientY;
            const endRadius = Math.hypot(
                Math.max(x, window.innerWidth - x),
                Math.max(y, window.innerHeight - y)
            );

            // @ts-ignore
            const transition = document.startViewTransition(async () => {
                saveConfig({
                    ...config,
                    theme: newTheme,
                    language: config.language
                }, true);
            });

            transition.ready.then(() => {
                const isDarkMode = newTheme === 'dark';
                const clipPath = isDarkMode
                    ? [`circle(${endRadius}px at ${x}px ${y}px)`, `circle(0px at ${x}px ${y}px)`]
                    : [`circle(0px at ${x}px ${y}px)`, `circle(${endRadius}px at ${x}px ${y}px)`];

                document.documentElement.animate(
                    {
                        clipPath: clipPath
                    },
                    {
                        // Interaction feedback budget: a theme switch is a direct
                        // response to a click, so keep it short. 500ms read as lag.
                        duration: 240,
                        easing: 'ease-out',
                        fill: 'forwards',
                        pseudoElement: isDarkMode ? '::view-transition-old(root)' : '::view-transition-new(root)'
                    }
                );
            });
        } else {
            // Fallback: direct switch (Linux or browsers without View Transition)
            await saveConfig({
                ...config,
                theme: newTheme,
                language: config.language
            }, true);
        }
    };

    return (
        <nav className="transition-colors duration-200 bg-canvas dark:bg-base-300">
            <div className="px-6 sm:px-8 relative" style={{ zIndex: 10 }}>
                {/* Flexbox 布局 - 子组件自己处理响应式 */}
                <div className="flex items-center h-16 gap-4">
                    {/* Logo - 使用父容器宽度做响应式 */}
                    <div className="@container/logo basis-[200px] shrink min-w-0">
                        <NavLogo />
                    </div>

                    {/* 导航菜单 - 自己处理响应式 */}
                    <div className="flex-1 flex justify-center">
                        <NavMenu navItems={navItems} />
                    </div>

                    {/* 设置按钮 - 自己处理响应式 */}
                    <NavSettings
                        theme={resolvedTheme}
                        onThemeToggle={toggleTheme}
                    />
                </div>
            </div>
        </nav>
    );
}

export default Navbar;
